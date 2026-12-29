//! The order of the latches, and a check of it in debug builds.
//!
//! An operation takes page latches, index latches and some mutexes, and holds
//! several at once. If two operations took two of them in opposite orders,
//! they could wait for each other for ever. So there is one order
//! ([`Level`]), and whoever waits for a latch must hold only what comes before
//! it. The places where that isn't so, and why they are safe, are in [`check`].
//!
//! Debug builds keep a list of what each operation holds. They panic with both
//! names when it asks for something in the wrong order, also if nobody else is
//! there and it wouldn't have to wait. An operation is a statement that ends in
//! any case (`trx::trx0finish`), or else a task. An attempt that never waits (`try_`)
//! only goes into the list: it gives up if somebody else has the latch, so it
//! can't be a part of a deadlock, whatever the order. But what it has got counts
//! for the next one that waits. Release builds keep nothing.
//!
//! The locks inside of the buffer pool have their own order
//! (`buf::pool::sync::LockLevel`). Nobody holds them while waiting for one of
//! these.

use std::ops::{Deref, DerefMut};

use crate::{
    innodb::innodb0types::PageId,
    rem::rem0types::IndexDef,
    ut::ut0sync::{Mutex, MutexGuard},
};

/// The order of all that a step takes, from the first to the last. Before all
/// of these come what a step never waits for: the turn of a transaction, the
/// dictionary latches, row locks, and room in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    /// The latch of an index and its pages: a secondary index before the
    /// clustered one, father before child, left before right.
    Tree,
    /// Where purge is.
    PurgeState,
    /// The page of the transaction system, and the dictionary header.
    Ids,
    /// Undo pages, and the header pages of the rollback segments.
    Undo,
    /// Page 0 of a tablespace.
    SpaceHeader,
    /// Inodes, extent descriptors, and new pages.
    Space,
    /// The header page of the insert buffer.
    IbufHeader,
    /// `ibuf_pessimistic_insert_mutex`.
    IbufPessimistic,
    /// `ibuf_mutex`.
    IbufMutex,
    /// The tree and the free list of the insert buffer.
    IbufTree,
    /// Bitmap pages, by their number.
    Bitmap,
    /// The undo logs of a transaction (`Trx::undo_logs`), in memory.
    UndoLogs,
    /// The mutex of a rollback segment. Whoever has it waits for nothing else.
    Rseg,
}

/// A mutex with a place in the order of the latches that nobody holds over an
/// `.await`, so a thread can block for it. Its guard isn't [`Send`]: a future
/// that holds it can't be spawned.
#[derive(Debug)]
pub struct StepMutex<T> {
    level: Level,
    mutex: Mutex<T>,
}

/// A held [`StepMutex`].
pub struct StepGuard<'a, T> {
    // Dropped first.
    guard: MutexGuard<'a, T>,
    _held: HeldToken,
}

impl<T> StepMutex<T> {
    pub(crate) fn new(level: Level, value: T) -> Self {
        StepMutex { level, mutex: Mutex::new(value) }
    }

    /// Locks it. The caller holds only what comes before it.
    pub fn lock(&self) -> StepGuard<'_, T> {
        let held = enter(self.level);
        StepGuard { guard: self.mutex.lock(), _held: held }
    }

    /// `None` if somebody has it.
    #[cfg(test)]
    pub(crate) fn try_lock(&self) -> Option<StepGuard<'_, T>> {
        let guard = self.mutex.try_lock()?;
        Some(StepGuard { guard, _held: note(Latch::Mutex(self.level)) })
    }
}

impl<T> Deref for StepGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for StepGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

/// What can be held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Latch {
    Mutex(Level),
    Index {
        id: u64,
        root: PageId,
        is_clust: bool,
        is_x: bool,
    },
    Page {
        pool: u64,
        b: u32,
        id: PageId,
        kind: PageKind,
    },
    /// Entries of the insert buffer are being merged into this page, which was
    /// just read. It stays latched while other pages are waited for, because
    /// nobody may see it before. Until then it counts as being read, so nobody
    /// who has a latch waits for it.
    Merge(PageId),
    /// A check of the whole tree with this root is running. It keeps the
    /// latch of the index while it waits for one page after the other, because
    /// nobody may change the tree in between.
    Check(PageId),
}

impl Latch {
    pub(crate) fn index(index: &IndexDef, is_x: bool) -> Self {
        Latch::Index {
            id: index.id,
            root: index.root_page_id(),
            is_clust: index.is_clust(),
            is_x,
        }
    }
}

/// What a page is, for its place in the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageKind {
    /// A page of the index `index`, with `next` on its right.
    Tree {
        index: u64,
        level: u16,
        next: u32,
    },
    Of(Level),
    /// Just allocated.
    New,
    /// Without a place in the order: pages of long values, which only the
    /// owner of the row knows, and pages that nothing is known about.
    Other,
}

/// One held latch, until it is dropped.
#[derive(Debug)]
pub(crate) struct HeldToken {
    #[cfg(all(debug_assertions, not(bufpool_loom)))]
    at: (held::Op, u64),
}

/// The caller is about to wait for the mutex of `level`. Panics if that is
/// against the order.
pub(crate) fn enter(level: Level) -> HeldToken {
    enter_latch(Latch::Mutex(level))
}

/// The caller is about to wait for `latch`, or has just waited for it. Panics
/// if that is against the order.
pub(crate) fn enter_latch(latch: Latch) -> HeldToken {
    #[cfg(all(debug_assertions, not(bufpool_loom)))]
    held::check_all(latch);
    note(latch)
}

/// The caller is about to wait for `what`, which has nothing to do with a
/// latch. Panics if it holds one. There are two exceptions: a page into which
/// the insert buffer is being [merged](Latch::Merge), and the latch of an index
/// whose whole tree is being [checked](Latch::Check).
pub(crate) fn may_wait_for(what: &str) {
    #[cfg(all(debug_assertions, not(bufpool_loom)))]
    held::check_none(what);
    #[cfg(not(all(debug_assertions, not(bufpool_loom))))]
    let _ = what;
}

/// The caller has got `latch` without waiting.
pub(crate) fn note(latch: Latch) -> HeldToken {
    #[cfg(all(debug_assertions, not(bufpool_loom)))]
    return held::note(latch);
    #[cfg(not(all(debug_assertions, not(bufpool_loom))))]
    {
        let _ = latch;
        HeldToken {}
    }
}

/// An operation that a task can hand over to another one before it has ended.
/// What is held belongs to the operation and not to the task, so each poll
/// has to be [within](Self::within) it. Whoever polls it waits for it, so what
/// they hold counts, too.
#[derive(Debug)]
pub(crate) struct Operation {
    #[cfg(all(debug_assertions, not(bufpool_loom)))]
    op: held::Op,
    #[cfg(all(debug_assertions, not(bufpool_loom)))]
    is_alone: bool,
}

impl Default for Operation {
    fn default() -> Self {
        Operation {
            #[cfg(all(debug_assertions, not(bufpool_loom)))]
            op: held::Op::new(),
            #[cfg(all(debug_assertions, not(bufpool_loom)))]
            is_alone: false,
        }
    }
}

impl Operation {
    /// An operation that nobody waits for, whoever polls it.
    pub(crate) fn alone() -> Self {
        Operation {
            #[cfg(all(debug_assertions, not(bufpool_loom)))]
            is_alone: true,
            ..Default::default()
        }
    }

    /// Runs `f` as a part of the operation.
    pub(crate) fn within<R>(&self, f: impl FnOnce() -> R) -> R {
        #[cfg(all(debug_assertions, not(bufpool_loom)))]
        let _back = held::switch_to(self.op, self.is_alone);
        f()
    }
}

#[cfg(all(test, not(bufpool_loom)))]
pub(crate) use held::names_of_holders;
#[cfg(all(debug_assertions, not(bufpool_loom)))]
pub(crate) use held::{holds_page, page_kind};

#[cfg(all(debug_assertions, not(bufpool_loom)))]
mod held {
    use std::{
        cell::RefCell,
        fmt,
        hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
        sync::{
            Mutex, MutexGuard, PoisonError,
            atomic::{AtomicU64, Ordering},
        },
    };

    // Shuttle runs all tasks on one thread, each with values of its own.
    #[cfg(innodb_shuttle)]
    use shuttle::thread_local;

    use super::{HeldToken, Latch, Level, PageKind};
    use crate::{
        buf::buf0zip::fil_page_get_type,
        fil::fil0types::{FIL_PAGE_DATA, FIL_PAGE_NEXT, FilPageType},
        fsp::{
            fsp0sys::DICT_IBUF_ID_MIN,
            fsp0types::{FSP_DICT_HDR_PAGE_NO, FSP_IBUF_HEADER_PAGE_NO},
        },
        innodb::innodb0types::PageId,
        mach::mach0data::{
            mach_read_from_2, mach_read_from_4, mach_read_from_8,
        },
        page::page0page::{PAGE_HEADER, PAGE_INDEX_ID, PAGE_LEVEL},
    };

    /// Who holds something: the running [`Operation`](super::Operation), or
    /// else the Tokio task, or else the thread.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub(crate) enum Op {
        Own(u64),
        Task(tokio::task::Id),
        Thread(u64),
    }

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn next() -> u64 {
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    thread_local! {
        // The last one runs, within the others. `true`: nobody waits for it.
        static RUNNING: RefCell<Vec<(Op, bool)>> =
            const { RefCell::new(Vec::new()) };
        static THREAD: Op = Op::Thread(next());
    }

    impl Op {
        pub(super) fn new() -> Self {
            Op::Own(next())
        }

        fn running() -> Self {
            RUNNING
                .with(|r| r.borrow().last().map(|r| r.0))
                .unwrap_or_else(Self::task)
        }

        /// The task without the operations in it, or else the thread.
        fn task() -> Self {
            match tokio::task::try_id() {
                Some(id) => Op::Task(id),
                None => THREAD.with(|t| *t),
            }
        }

        /// The running operation and those that wait for it. Not a thread
        /// without a task: tests poll several futures there by hand, and hold
        /// latches in between. In Shuttle, each thread is a task.
        fn all_running() -> Vec<Self> {
            let mut all = Vec::new();
            let alone = RUNNING.with(|r| {
                r.borrow().iter().rev().any(|(op, is_alone)| {
                    all.push(*op);
                    *is_alone
                })
            });
            if !alone {
                all.push(Self::task());
            }
            if cfg!(not(innodb_shuttle)) {
                all.retain(|op| !matches!(op, Op::Thread(_)));
            }
            all
        }
    }

    /// Goes back to the operation from before when it is dropped.
    pub(super) struct Back;

    pub(super) fn switch_to(op: Op, is_alone: bool) -> Back {
        RUNNING.with(|r| r.borrow_mut().push((op, is_alone)));
        Back
    }

    impl Drop for Back {
        fn drop(&mut self) {
            RUNNING.with(|r| r.borrow_mut().pop());
        }
    }

    type Held = Vec<(Op, u64, Latch)>;

    /// What is held in the whole process, in parts so that the operations
    /// don't wait for each other here.
    static HELD: [Mutex<Held>; 64] = [const { Mutex::new(Vec::new()) }; 64];

    /// The part with all that `op` holds.
    fn part(op: Op) -> MutexGuard<'static, Held> {
        let n = BuildHasherDefault::<DefaultHasher>::default().hash_one(op);
        lock(&HELD[n as usize % HELD.len()])
    }

    fn lock(part: &'static Mutex<Held>) -> MutexGuard<'static, Held> {
        part.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What the running operation holds, and those that wait for it.
    fn mine() -> Vec<Latch> {
        let mut held = Vec::new();
        for op in Op::all_running() {
            let part = part(op);
            held.extend(part.iter().filter(|h| h.0 == op).map(|h| h.2));
        }
        held
    }

    pub(super) fn note(latch: Latch) -> HeldToken {
        let at = (Op::running(), next());
        part(at.0).push((at.0, at.1, latch));
        HeldToken { at }
    }

    impl Drop for HeldToken {
        fn drop(&mut self) {
            let (op, n) = self.at;
            part(op).retain(|h| h.1 != n);
        }
    }

    /// Whether the running operation holds the frame `b`, or any one without
    /// `b`, of the pool `pool`.
    pub(crate) fn holds_page(pool: u64, b: Option<u32>) -> bool {
        mine().iter().any(|l| {
            matches!(l, Latch::Page { pool: p, b: x, .. }
                if *p == pool && b.is_none_or(|b| b == *x))
        })
    }

    /// Who holds the frame `b` of the pool `pool`, with all else that each of
    /// them holds.
    #[cfg(test)]
    pub(crate) fn names_of_holders(pool: u64, b: u32) -> Vec<String> {
        let mut names = Vec::new();
        for part in &HELD {
            let part = lock(part);
            let has = |h: &&(Op, u64, Latch)| {
                matches!(h.2, Latch::Page { pool: p, b: x, .. }
                    if (p, x) == (pool, b))
            };
            for (op, ..) in part.iter().filter(has) {
                let all = part.iter().filter(|h| h.0 == *op);
                let all: Vec<_> = all.map(|h| h.2.to_string()).collect();
                names.push(format!("{op:?} with {}", all.join(", ")));
            }
        }
        names
    }

    pub(super) fn check_all(new: Latch) {
        let held = mine();
        for h in &held {
            if let Err(why) = check(&held, *h, new) {
                let all: Vec<_> = held.iter().map(Latch::to_string).collect();
                panic!(
                    "wrong order of latches: {new} is wanted after {h} \
                     ({why}). Held: {}",
                    all.join(", ")
                );
            }
        }
    }

    pub(super) fn check_none(what: &str) {
        let held = mine();
        let may_stay = |l: &Latch| match l {
            Latch::Page { id, .. } => held.contains(&Latch::Merge(*id)),
            Latch::Index { root, .. } => held.contains(&Latch::Check(*root)),
            l => matches!(l, Latch::Merge(_) | Latch::Check(_)),
        };
        let held = held.iter().filter(|l| !may_stay(l));
        let held: Vec<_> = held.map(Latch::to_string).collect();
        assert!(
            held.is_empty(),
            "a wait with latches: for {what}. Held: {}",
            held.join(", ")
        );
    }

    /// Whether whoever has `held`, and `h` among it, may wait for `new`.
    fn check(
        held: &[Latch],
        h: Latch,
        new: Latch,
    ) -> Result<(), &'static str> {
        let (Some(first), Some(then)) = (h.level(), new.level()) else {
            return Ok(());
        };
        let has = |f: &dyn Fn(&Latch) -> bool| held.iter().any(f);
        if then > first {
            return Ok(());
        }
        if then == first {
            return match (h, new) {
                (Latch::Mutex(_), _) | (_, Latch::Mutex(_)) => {
                    Err("it is the same kind")
                }
                _ if matches!(first, Level::Tree | Level::IbufTree) => {
                    check_trees(held, h, new)
                }
                (Latch::Page { id: a, .. }, Latch::Page { id: b, .. })
                    if first == Level::Bitmap
                        && (b.space_id, b.page_no)
                            < (a.space_id, a.page_no) =>
                {
                    Err("bitmap pages go by their number")
                }
                (Latch::Page { id: a, .. }, Latch::Page { id: b, .. })
                    if first == Level::SpaceHeader
                        && a.space_id != b.space_id =>
                {
                    Err("only one tablespace at a time")
                }
                _ => Ok(()),
            };
        }
        // Whoever has page 0 of a tablespace is alone with the pages that say
        // what is free in it.
        if let Latch::Page { id, .. } = new
            && then == Level::Space
            && has(&|l| {
                matches!(l, Latch::Page { id: x, kind, .. }
                    if *kind == PageKind::Of(Level::SpaceHeader)
                        && x.space_id == id.space_id)
            })
        {
            return Ok(());
        }
        // Inner pages are only used with the latch of their index. Whoever has
        // it exclusively is alone with them, also after page 0.
        if let Latch::Page {
            kind: PageKind::Tree { index, level: 1.., .. },
            ..
        } = new
            && has(
                &|l| matches!(l, Latch::Index { id, is_x: true, .. } if *id == index),
            )
        {
            return Ok(());
        }
        Err("it comes before that")
    }

    /// [`check`] for two latches of trees.
    fn check_trees(
        held: &[Latch],
        h: Latch,
        new: Latch,
    ) -> Result<(), &'static str> {
        // Whether the index is clustered, if its latch is still held.
        let is_clust = |i: u64| {
            held.iter().find_map(|l| match l {
                Latch::Index { id, is_clust, .. } if *id == i => {
                    Some(*is_clust)
                }
                _ => None,
            })
        };
        let of = |l: Latch| match l {
            Latch::Index { id, .. } => Some(id),
            Latch::Page { kind: PageKind::Tree { index, .. }, .. } => {
                Some(index)
            }
            _ => None,
        };
        let (Some(a), Some(b)) = (of(h), of(new)) else { return Ok(()) };
        match new {
            Latch::Index { .. } if a == b => {
                Err("the latch of an index comes before its pages")
            }
            Latch::Index { is_clust: false, .. }
                if is_clust(a) == Some(true) =>
            {
                Err("the clustered index comes after the secondary ones")
            }
            Latch::Page {
                id,
                kind: PageKind::Tree { level, next, .. },
                ..
            } if a == b => {
                let Latch::Page {
                    id: old,
                    kind: PageKind::Tree { level: below, .. },
                    ..
                } = h
                else {
                    return Ok(());
                };
                // Inner pages: as in [`check`]. In the insert buffer, the pages
                // of the free list still look like leaves.
                let alone = (level > 0 || a >= DICT_IBUF_ID_MIN)
                    && held.iter().any(|l| {
                        matches!(l, Latch::Index { id, is_x: true, .. }
                            if *id == a)
                    });
                if alone || id == old {
                    Ok(())
                } else if level > below {
                    Err("father before child")
                } else if level == below && next == old.page_no {
                    Err("left before right")
                } else {
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    /// What the page `id` is. Its bytes are `frame`.
    pub(crate) fn page_kind(id: PageId, frame: &[u8]) -> PageKind {
        let ty = fil_page_get_type(frame);
        let is = |t: FilPageType| ty == t as u16;
        let level = if is(FilPageType::Index) {
            return PageKind::Tree {
                index: mach_read_from_8(&frame[PAGE_HEADER + PAGE_INDEX_ID..]),
                level: mach_read_from_2(&frame[PAGE_HEADER + PAGE_LEVEL..]),
                next: mach_read_from_4(&frame[FIL_PAGE_NEXT..]),
            };
        } else if is(FilPageType::UndoLog) {
            Level::Undo
        } else if is(FilPageType::Inode) || is(FilPageType::Xdes) {
            Level::Space
        } else if is(FilPageType::FspHdr) {
            Level::SpaceHeader
        } else if is(FilPageType::IbufBitmap) {
            Level::Bitmap
        } else if is(FilPageType::IbufFreeList) {
            Level::IbufTree
        } else if is(FilPageType::TrxSys) {
            Level::Ids
        } else if is(FilPageType::Sys) {
            match (id.space_id, id.page_no) {
                (0, FSP_IBUF_HEADER_PAGE_NO) => Level::IbufHeader,
                // Tests have databases without a dictionary, where this is the
                // header of a rollback segment. That begins with its size, and
                // the dictionary header with the next row id.
                (0, FSP_DICT_HDR_PAGE_NO)
                    if mach_read_from_4(&frame[FIL_PAGE_DATA..]) == 0 =>
                {
                    Level::Ids
                }
                _ => Level::Undo,
            }
        } else {
            return PageKind::Other;
        };
        PageKind::Of(level)
    }

    impl Latch {
        fn level(&self) -> Option<Level> {
            match *self {
                Latch::Mutex(l) => Some(l),
                Latch::Index { id: index, .. }
                | Latch::Page { kind: PageKind::Tree { index, .. }, .. } => {
                    Some(match index >= DICT_IBUF_ID_MIN {
                        true => Level::IbufTree,
                        false => Level::Tree,
                    })
                }
                Latch::Page { kind: PageKind::Of(l), .. } => Some(l),
                Latch::Page { kind: PageKind::New, .. } => Some(Level::Space),
                Latch::Page { kind: PageKind::Other, .. }
                | Latch::Merge(_)
                | Latch::Check(_) => None,
            }
        }
    }

    impl fmt::Display for Latch {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Latch::Mutex(l) => write!(f, "the mutex {l:?}"),
                Latch::Index { id, root, is_x, .. } => {
                    let mode = if *is_x { "X" } else { "S" };
                    write!(f, "the {mode} latch of index {id} (root {root})")
                }
                Latch::Page { id, kind, .. } => match kind {
                    PageKind::Tree { index, level, .. } => {
                        write!(f, "page {id} (index {index}, level {level})")
                    }
                    PageKind::Of(l) => write!(f, "page {id} ({l:?})"),
                    k => write!(f, "page {id} ({k:?})"),
                },
                Latch::Merge(id) => write!(f, "the merge into page {id}"),
                Latch::Check(id) => write!(f, "the check of tree {id}"),
            }
        }
    }
}

#[cfg(all(test, not(any(bufpool_loom, innodb_shuttle))))]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::{Level::*, *};

    const IBUF: u64 = crate::fsp::fsp0sys::DICT_IBUF_ID_MIN;

    fn page(space_id: u32, page_no: u32, kind: PageKind) -> Latch {
        let id = PageId { space_id, page_no };
        Latch::Page { pool: u64::MAX, b: page_no, id, kind }
    }

    fn of(level: Level, space_id: u32, page_no: u32) -> Latch {
        page(space_id, page_no, PageKind::Of(level))
    }

    fn tree(index: u64, level: u16, page_no: u32, next: u32) -> Latch {
        page(0, page_no, PageKind::Tree { index, level, next })
    }

    fn index(id: u64, is_clust: bool, is_x: bool) -> Latch {
        let root = PageId { space_id: 0, page_no: 100 };
        Latch::Index { id, root, is_clust, is_x }
    }

    /// The message if `new` may not be waited for after `held`.
    fn wrong(held: &[Latch], new: Latch) -> Option<String> {
        let op = Operation::default();
        let r = op.within(|| {
            let _held: Vec<_> = held.iter().map(|l| note(*l)).collect();
            catch_unwind(AssertUnwindSafe(|| enter_latch(new)))
        });
        r.err().map(|e| *e.downcast::<String>().unwrap())
    }

    /// Each kind of latch comes after those before it, and never before.
    #[test]
    fn there_is_one_order() {
        let all = [
            index(1, false, false),
            tree(1, 0, 101, 0),
            Latch::Mutex(PurgeState),
            of(Ids, 0, 5),
            of(Undo, 0, 6),
            of(SpaceHeader, 0, 0),
            of(Space, 0, 2),
            of(IbufHeader, 0, 3),
            Latch::Mutex(IbufPessimistic),
            Latch::Mutex(IbufMutex),
            index(IBUF, true, false),
            tree(IBUF, 0, 4, 0),
            of(Bitmap, 0, 1),
            Latch::Mutex(UndoLogs),
            Latch::Mutex(Rseg),
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_eq!(wrong(&[*a], *b), None);
                let e = wrong(&[*b], *a).expect("the wrong order");
                assert!(e.contains(&a.to_string()), "{e}");
                assert!(e.contains(&b.to_string()), "{e}");
            }
        }
    }

    /// The order within one tree, and of two indexes.
    #[test]
    fn trees_have_an_order() {
        let ok = |held: &[Latch], new| assert_eq!(wrong(held, new), None);
        let bad = |held: &[Latch], new, why: &str| {
            let e = wrong(held, new).expect(why);
            assert!(e.contains(why), "{e}");
        };
        let (father, left) = (tree(1, 1, 10, 0), tree(1, 0, 11, 12));
        let right = tree(1, 0, 12, 13);
        ok(&[father, left], right);
        bad(&[left], father, "father before child");
        bad(&[right], left, "left before right");
        // Also with the whole tree: readers go to the right without its latch.
        bad(&[index(1, true, true), right], left, "left before right");
        ok(&[index(1, true, true), left], father);
        bad(&[left], index(1, true, false), "comes before its pages");
        ok(&[index(1, false, false), left], index(2, true, false));
        bad(&[index(2, true, false)], index(1, false, false), "clustered");
        // After page 0, only inner pages, and only with the whole tree.
        let space = of(SpaceHeader, 0, 0);
        ok(&[index(1, true, true), space], father);
        bad(&[index(1, true, false), space], father, "it comes before");
        bad(&[index(1, true, true), space], left, "it comes before");
    }

    /// What is protected by something else can come later.
    #[test]
    fn some_have_a_guard() {
        let (header, inode) = (of(SpaceHeader, 7, 0), of(Space, 7, 2));
        let mutex = Latch::Mutex(IbufMutex);
        assert_eq!(wrong(&[header, mutex], inode), None);
        assert!(wrong(&[of(SpaceHeader, 8, 0), mutex], inode).is_some());
        assert!(wrong(&[of(SpaceHeader, 8, 0)], header).is_some());
        let rseg = Latch::Mutex(Rseg);
        assert!(wrong(&[header], of(Undo, 0, 6)).is_some());
        assert!(wrong(&[of(Bitmap, 7, 5)], of(Bitmap, 7, 1)).is_some());
        assert_eq!(wrong(&[of(Bitmap, 7, 1)], of(Bitmap, 7, 5)), None);
        assert!(wrong(&[rseg], rseg).is_some());
        let blob = page(7, 9, PageKind::Other);
        assert_eq!(wrong(&[of(Bitmap, 7, 1)], blob), None);
    }

    /// What an operation holds belongs to it, and not to the task that runs it.
    #[test]
    fn an_operation_takes_its_latches_along() {
        let op = Operation::default();
        let held = op.within(|| enter(Rseg));
        drop(enter(UndoLogs));
        let again = || {
            let r = || catch_unwind(|| drop(enter(UndoLogs)));
            op.within(r).is_err()
        };
        assert!(again());
        std::thread::scope(|s| {
            assert!(s.spawn(again).join().unwrap());
        });
        let wait = || op.within(|| may_wait_for("room"));
        assert!(catch_unwind(wait).is_err());
        drop(held);
        assert!(!again());
        wait();
    }

    /// Only the page into which entries are merged may stay latched.
    #[test]
    fn a_merge_waits_with_its_page() {
        let op = Operation::default();
        let waits =
            || catch_unwind(|| op.within(|| may_wait_for("a page"))).is_ok();
        let leaf = tree(1, 0, 5, 6);
        let page = op.within(|| note(leaf));
        assert!(!waits());
        let id = PageId { space_id: 0, page_no: 5 };
        let _merge = op.within(|| note(Latch::Merge(id)));
        assert!(waits());
        let other = op.within(|| note(tree(1, 0, 6, 7)));
        assert!(!waits());
        drop((page, other));
        assert!(waits());
    }

    /// The check of a whole tree keeps the latch of its index, and nobody else
    /// does.
    #[test]
    fn a_check_waits_with_its_index() {
        let op = Operation::default();
        let waits =
            || catch_unwind(|| op.within(|| may_wait_for("a page"))).is_ok();
        let latch = index(1, false, true);
        let _index = op.within(|| note(latch));
        assert!(!waits());
        let Latch::Index { root, .. } = latch else { unreachable!() };
        let _check = op.within(|| note(Latch::Check(root)));
        assert!(waits());
        let _page = op.within(|| note(tree(1, 0, 5, 6)));
        assert!(!waits());
    }

    /// Whoever waits for an operation must not hold anything that comes later
    /// either.
    #[test]
    fn an_operation_within_another_one() {
        let (outer, inner) = (Operation::default(), Operation::default());
        let bad = |op: &Operation| {
            catch_unwind(|| op.within(|| drop(enter(UndoLogs)))).is_err()
        };
        let _held = outer.within(|| enter(Rseg));
        assert!(!bad(&inner));
        outer.within(|| {
            assert!(bad(&inner));
            assert!(!bad(&Operation::alone()));
        });
    }

    #[test]
    fn a_page_has_its_holders() {
        let b = 4_000_000;
        let _page = note(page(1, b, PageKind::New));
        let _mutex = enter(IbufMutex);
        let [name] = &names_of_holders(u64::MAX, b)[..] else {
            panic!("one holder")
        };
        assert!(name.contains("IbufMutex") && name.contains("New"), "{name}");
    }
}
