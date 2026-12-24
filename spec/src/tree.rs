//! A B-tree whose pages are split with one page latch at a time.
//!
//! **One action is one page latch.** A thread latches a page, reads or
//! changes it, and lets go, all in one step that nobody can look into. That
//! is sound as long as the thread waits for nothing else in between, which
//! is what [`crate::latches`] is about. Where a latch is held from one step
//! to the next, the state says so ([`State::latched`]).
//!
//! Keys are small numbers. The page `NIL` (0) stands for "no page".

use std::fmt;

use stateright::{Model, Property};

/// The most pages a state has room for, with the unused page 0.
pub const MAX_PAGES: usize = 14;
/// The largest key. Keys start at 1; 0 is "below every key".
pub const MAX_KEY: usize = 6;
/// The high key of the last page of a level: above every key.
pub const INF: u8 = 7;
/// No page.
pub const NIL: u8 = 0;
/// The root keeps its page number.
pub const ROOT: u8 = 1;
/// No limit on a counter of [`Config`].
pub const UNLIMITED: u8 = u8::MAX;

/// A set of keys, one bit for each.
type Keys = u8;

fn bit(key: u8) -> Keys {
    1 << key
}

fn below(key: u8) -> Keys {
    ((1u16 << key) - 1) as u8
}

fn from(key: u8) -> Keys {
    !below(key)
}

fn min_key(keys: Keys) -> u8 {
    keys.trailing_zeros() as u8
}

fn max_key(keys: Keys) -> u8 {
    7 - keys.leading_zeros() as u8
}

/// A page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Page {
    /// Whether the page belongs to the tree.
    pub used: bool,
    /// 0 for a leaf.
    pub level: u8,
    /// The keys of the rows, or of the node pointers.
    pub keys: Keys,
    /// The child of each node pointer; `NIL` on a leaf.
    pub child: [u8; MAX_KEY + 1],
    /// The high key: all keys of the page are below it.
    pub high: u8,
    /// The right neighbour.
    pub next: u8,
    /// `NIL` on the first page of a level. On other pages it leads to the
    /// left, but **nobody follows it**, see [`Prev`].
    pub prev: u8,
    /// The split that made the right neighbour may lack its node pointer.
    pub unfinished: bool,
    /// The lower limit of the page. **The engine doesn't store it**, and no
    /// step looks at it. Only the invariants do.
    pub low: u8,
}

const FREE: Page = Page {
    used: false,
    level: 0,
    keys: 0,
    child: [NIL; MAX_KEY + 1],
    high: 0,
    next: NIL,
    prev: NIL,
    unfinished: false,
    low: 0,
};

/// What a thread was asked to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Op {
    /// Looks up a key.
    Search,
    /// Inserts a row, and splits the page if it is full.
    Insert,
    /// Inserts a row through the insert buffer if possible, that is without
    /// reading the leaf. Otherwise like `Insert`.
    BufferedInsert,
    /// Removes a row (what purge does).
    Delete,
    /// Reads all rows from left to right.
    ScanForward,
    /// Reads all rows from right to left.
    ScanBackward,
}

/// A split that still has to be finished. All of it can be found again by
/// looking at the page left of the new one. With [`Config::one_finish`], the
/// thread remembers only the level and the key, and the pages are `NIL`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Split {
    pub level: u8,
    /// The first key that belongs to the new page.
    pub key: u8,
    /// The page that was split (`P`).
    pub left: u8,
    /// The new page (`N`).
    pub new: u8,
    /// [`Prev::Hint`] only: the page whose `prev` has to be set (`R`), `NIL`
    /// if there is none. Who takes over from somebody else has to look at the
    /// new page first.
    pub right: Option<u8>,
}

/// Where a thread is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Pc {
    Idle,
    /// Is about to latch the page `at`, on the way to a leaf.
    Down,
    /// Step 2: is about to latch `at`, on the way to the father of the new
    /// page.
    Post,
    /// [`Prev::Hint`] only: is about to look which page is right of `at`.
    FindRight,
    /// `Prev::Hint` and `Exact` only: is about to set `prev` on the page right
    /// of `at`.
    SetPrev,
    /// Step 3: is about to latch `at`, to clear the flag on the page left of
    /// the new one.
    ClearFlag,
    /// A forward scan that has read `at` and still holds its latch.
    ScanHolds,
    /// `ForwardScanLetsGo` only: is about to latch `at` with empty hands.
    ScanHop,
    /// `Prev::Hint` and `Exact` only: a backward scan that has read `at` and
    /// holds nothing.
    ScanParked,
    /// The same, about to latch `at`, on the way to the left neighbour of
    /// `came_from`.
    ScanWalk {
        came_from: u8,
    },
    /// `ParentBeforeLink` only: is about to link the new page.
    LinkLate,
}

/// A thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Thread {
    pub pc: Pc,
    pub op: Op,
    pub key: u8,
    pub at: u8,
    /// The lower limit of the page `at`. The thread knows it without a look at
    /// the page: it is the key of the node pointer, or the high key of the
    /// page before.
    pub low: u8,
    /// [`Config::lazy_merges`]: the page that `at` was read from. The thread
    /// keeps its latch, shared, until it has latched `at`.
    pub held: u8,
    /// The split this thread is finishing.
    pub split: Option<Split>,
    /// The split of the father, which step 2 had to make. Its turn comes
    /// when `split` is finished.
    pub split_above: Option<Split>,
    /// Scans: the rows found so far.
    pub found: Keys,
    /// Scans: the rows that were in the tree all the time since the start.
    pub always_there: Keys,
    /// Scans: everything on this side of the key has been read.
    pub bound: u8,
    /// `ScanParked`: the page has changed since (the modify clock).
    pub stale: bool,
}

const IDLE: Thread = Thread {
    pc: Pc::Idle,
    op: Op::Search,
    key: 0,
    at: NIL,
    low: 0,
    held: NIL,
    split: None,
    split_above: None,
    found: 0,
    always_there: 0,
    bound: 0,
    stale: false,
};

/// Something that must not happen, noticed in the middle of a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fault {
    /// An operation's result isn't that of a plain set of keys.
    WrongAnswer,
    /// A scan missed a row, or found rows out of order or twice.
    WrongScan,
    /// Somebody latched a page that isn't in the tree any more.
    FreedPage,
    /// The key's node pointer already leads to another page.
    PointerClash,
    /// A step met something it relies on not happening.
    Unexpected,
}

/// Everything: the pages, the threads, and the set of keys that the tree is
/// compared with.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct State {
    pub pages: [Page; MAX_PAGES],
    pub threads: [Thread; 3],
    /// The plain set. An operation is applied to it in the same step in which
    /// it takes effect in the tree, and its result is compared there.
    pub set: Keys,
    pub fault: Option<Fault>,
    pub ops_left: u8,
    pub merges_left: u8,
    pub crashes_left: u8,
    /// Whether a split was left unfinished: by a crash, or because there was
    /// no page for the father.
    pub abandoned: bool,
}

/// A deliberate mistake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Broken {
    /// The node pointer is added before the new page is linked.
    ParentBeforeLink,
    /// Nobody compares the key with the high key.
    NoHighKeyCheck,
    /// Merges don't wait for the threads that hold the index latch.
    MergeWithoutIndexLatch,
    /// A split lets go of the index latch between its steps.
    IndexLatchPerStep,
    /// The new page doesn't take over the flag of the page that is split.
    FlagNotInherited,
    /// Step 3 clears the flag of the page that was split, and doesn't look
    /// whether it belongs to this split.
    FlagClearedBlindly,
    /// The page that stays in a merge doesn't take over the flag of the other
    /// one.
    MergeLosesFlag,
    /// A page is merged into its left neighbour although that one has another
    /// father.
    MergeAcrossFathers,
    /// The page that stays in a merge keeps its high key.
    MergeKeepsHighKey,
    /// A merge takes the next page from the father, and not from `next`.
    MergeTrustsFather,
    /// When a page is removed, its node pointer stays.
    RemovalLeavesPointer,
    /// When a page is removed with those above it, `next` isn't changed on
    /// this level.
    RemovalForgetsNext(u8),
    /// When the range of a removed page goes to the right, the first node
    /// pointers there keep their key.
    RemovalKeepsFirstKey,
    /// A page counts as an only child if the father has one node pointer.
    RemovalCountsPointers,
    /// Each level of a removal is a mini-transaction of its own, from the
    /// leaf upwards.
    RemovalPerLevel,
    /// With lazy merges, a search lets go of a page before it latches the
    /// child.
    LetsGoOfFather,
    /// With lazy merges, a search lets go of a page before it latches the
    /// one to the right.
    LetsGoOfLeftPage,
    /// With lazy merges, a split is finished in two steps, by the page numbers
    /// that the thread remembers.
    SplitRemembersPages,
    /// A lazy merge doesn't wait for those who hold the father.
    MergeWithoutFather,
    /// When children move between two pages, the node pointer of the right
    /// one keeps its key.
    ShiftKeepsPointer,
    /// Children move between two pages although the right one has no node
    /// pointer yet.
    ShiftIgnoresFlag,
    /// The insert buffer is used for a page with the flag.
    BufferIgnoresFlag,
    /// A forward scan lets go of a page before it latches the next one.
    ForwardScanLetsGo,
}

/// How a backward scan gets to the left neighbour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prev {
    /// The design: it searches for the last page that begins below this one.
    Unused,
    /// The first proposal, which is **wrong**: a split sets `right.prev` in a
    /// step of its own. In between, or if two of these steps overtake each
    /// other, the link leads too far left, and the scan goes right from there.
    Hint,
    /// Also **wrong**: that step latches the new page and the right one
    /// together, so that no late step can move the link back.
    Exact,
}

/// The bounds of a run.
#[derive(Clone, Debug)]
pub struct Config {
    /// At most 3.
    pub threads: usize,
    /// Keys are 1 to this, at most [`MAX_KEY`].
    pub keys: u8,
    /// Rows or node pointers per page.
    pub page_size: u32,
    /// Pages of the tablespace, less than [`MAX_PAGES`].
    pub pages: usize,
    /// What threads may do.
    pub ops: Vec<Op>,
    /// How many threads may scan at the same time.
    pub scans: usize,
    /// How many operations are started in total, or [`UNLIMITED`].
    pub op_limit: u8,
    pub merges: u8,
    pub crashes: u8,
    /// Steps 2 and 3 of a split are one: the father and the page with the
    /// flag are latched together.
    pub one_finish: bool,
    /// Merges don't take the index latch. They latch the father and the two
    /// pages, and everybody keeps a page latched until they have the page it
    /// leads to.
    pub lazy_merges: bool,
    /// Before a merge, a page may be split to make room for a longer key.
    /// Only step 1 is done.
    pub make_room: bool,
    /// Rows inserted one after the other before the run starts.
    pub start_with: Vec<u8>,
    /// If it isn't empty, the run starts with this tree, which has the rows
    /// of `start_with`: for each level below the root, from the leaves
    /// upwards, the lower limits of its pages.
    pub start_tree: Vec<Vec<u8>>,
    pub prev: Prev,
    pub broken: Option<Broken>,
    /// Checks only this property.
    pub only: Option<&'static str>,
    /// Instead of the properties, look for the situations of
    /// [`SITUATIONS`]. A model in which they don't come up shows nothing.
    pub situations: bool,
    /// Counts states that differ only in page numbers or in the order of the
    /// threads once. Off, a counterexample is easier to read.
    pub symmetry: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            threads: 2,
            keys: 4,
            page_size: 2,
            pages: MAX_PAGES - 1,
            ops: vec![Op::Search, Op::Insert, Op::Delete],
            scans: 1,
            op_limit: UNLIMITED,
            merges: 0,
            crashes: 0,
            one_finish: false,
            lazy_merges: false,
            make_room: false,
            start_with: vec![],
            start_tree: vec![],
            prev: Prev::Unused,
            broken: None,
            only: None,
            situations: false,
            symmetry: true,
        }
    }
}

/// A step, with the state it leads to.
#[derive(Clone, PartialEq)]
pub struct Action {
    pub what: String,
    pub next: Box<State>,
}

impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.what)
    }
}

impl Page {
    fn len(&self) -> u32 {
        self.keys.count_ones()
    }

    /// The child whose node pointer is the last one at or below `key`.
    /// And its key.
    fn child_for(&self, key: u8) -> (u8, u8) {
        let k = self.keys & below(key + 1);
        if k == 0 {
            return (NIL, 0);
        }
        (self.child[max_key(k) as usize], max_key(k))
    }

    fn insert(&mut self, key: u8, child: u8) {
        self.keys |= bit(key);
        self.child[key as usize] = child;
    }

    /// Whether the node pointer at `key` leads to `child`.
    fn points_to(&self, key: u8, child: u8) -> bool {
        self.keys & bit(key) != 0 && self.child[key as usize] == child
    }

    /// The two halves of a split at `first`: what stays on the page `at`, and
    /// what goes to the new page.
    fn cut(self, first: u8, at: u8, new: u8) -> (Page, Page) {
        let (mut left, mut right) = (self, self);
        left.retain(below(first));
        left.high = first;
        left.next = new;
        left.unfinished = true;
        // The flag is about the right neighbour, and that is the new page's
        // now. So `right` keeps it.
        right.retain(from(first));
        right.prev = at;
        right.low = first;
        (left, right)
    }

    /// Keeps only `keep`.
    fn retain(&mut self, keep: Keys) {
        self.keys &= keep;
        for k in 0..=MAX_KEY {
            if self.keys & bit(k as u8) == 0 {
                self.child[k] = NIL;
            }
        }
    }
}

/// One line for each page, from the root to the leaves and from left to right,
/// and one for each thread.
impl fmt::Debug for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut pages: Vec<_> = self.used().collect();
        pages.sort_by_key(|(_, p)| (u8::MAX - p.level, p.low));
        for (i, p) in pages {
            write!(f, "  level {} page {i}:", p.level)?;
            for k in (0..=MAX_KEY as u8).filter(|&k| p.keys & bit(k) != 0) {
                match p.child[k as usize] {
                    NIL => write!(f, " {k}")?,
                    c => write!(f, " {k}->{c}")?,
                }
            }
            write!(f, ", high {}, prev {}, next {}", p.high, p.prev, p.next)?;
            writeln!(f, "{}", if p.unfinished { ", unfinished" } else { "" })?;
        }
        for t in self.threads.iter().filter(|t| t.pc != Pc::Idle) {
            writeln!(f, "  {t:?}")?;
        }
        write!(f, "  fault: {:?}", self.fault)
    }
}

impl State {
    pub fn page(&self, p: u8) -> &Page {
        &self.pages[p as usize]
    }

    fn page_mut(&mut self, p: u8) -> &mut Page {
        &mut self.pages[p as usize]
    }

    /// The pages of the tree.
    pub fn used(&self) -> impl Iterator<Item = (u8, &Page)> {
        self.pages
            .iter()
            .enumerate()
            .filter(|(_, p)| p.used)
            .map(|(i, p)| (i as u8, p))
    }

    /// The page whose `next` is `p`.
    pub fn left_of(&self, p: u8) -> Option<u8> {
        self.used().find(|(_, q)| q.next == p).map(|(i, _)| i)
    }

    /// The page above `p` in whose range `p` lies. The node pointer to `p` is
    /// there, or is missing there.
    pub fn father(&self, p: u8) -> Option<u8> {
        let (level, low) = (self.page(p).level + 1, self.page(p).low);
        self.used()
            .find(|(_, q)| q.level == level && q.low <= low && low < q.high)
            .map(|(f, _)| f)
    }

    /// Whether a thread holds the latch of `p` from one step to the next, so
    /// that nobody can change the page. Only forward scans do, and with lazy
    /// merges everybody on the way down or to the right.
    pub fn latched(&self, p: u8) -> bool {
        self.threads.iter().any(|t| {
            t.pc == Pc::ScanHolds && t.at == p || p != NIL && t.held == p
        })
    }

    pub fn all_idle(&self) -> bool {
        self.threads.iter().all(|t| t.pc == Pc::Idle)
    }

    pub fn any_unfinished(&self) -> bool {
        self.used().any(|(_, p)| p.unfinished)
    }

    /// The modify clock of `p` changes.
    fn modified(&mut self, p: u8) {
        for t in &mut self.threads {
            if t.pc == Pc::ScanParked && t.at == p {
                t.stale = true;
            }
        }
    }

    /// Free pages to choose from. They only differ if somebody still knows
    /// the number of one.
    fn free_pages(&self, limit: usize) -> Vec<u8> {
        let mut out = vec![];
        let mut unknown = None;
        for p in 1..=limit as u8 {
            if self.page(p).used {
                continue;
            }
            if self.threads.iter().any(|t| t.knows(p))
                || self.used().any(|(_, q)| q.child.contains(&p))
            {
                out.push(p);
            } else if unknown.is_none() {
                unknown = Some(p);
            }
        }
        out.extend(unknown);
        out
    }

    /// The same state with other page numbers and the threads in another
    /// order: the one that stands for all of them.
    pub fn canonical(&self, threads: usize) -> State {
        let mut order: Vec<u8> = (1..MAX_PAGES as u8).collect();
        order.sort_by_key(|&p| {
            let q = self.page(p);
            (p != ROOT, !q.used, q.level, q.low, p)
        });
        let mut map = [NIL; MAX_PAGES];
        for (i, &p) in order.iter().enumerate() {
            map[p as usize] = i as u8 + 1;
        }
        let m = |p: u8| map[p as usize];
        let mut s = *self;
        for &p in &order {
            let mut q = *self.page(p);
            q.next = m(q.next);
            q.prev = m(q.prev);
            q.child = q.child.map(m);
            *s.page_mut(m(p)) = q;
        }
        let split = |x: Split| Split {
            left: m(x.left),
            new: m(x.new),
            right: x.right.map(m),
            ..x
        };
        for t in &mut s.threads {
            t.at = m(t.at);
            t.held = m(t.held);
            t.split = t.split.map(split);
            t.split_above = t.split_above.map(split);
            if let Pc::ScanWalk { came_from } = t.pc {
                t.pc = Pc::ScanWalk { came_from: m(came_from) };
            }
        }
        s.threads[..threads].sort();
        s
    }
}

impl Thread {
    /// Whether the thread holds the index latch, shared.
    pub fn holds_index_latch(&self, broken: Option<Broken>) -> bool {
        match self.pc {
            Pc::Idle | Pc::ScanHolds | Pc::ScanHop | Pc::ScanParked => false,
            Pc::Down | Pc::ScanWalk { .. } => true,
            // Within step 2 it is held in any case, on the way down.
            Pc::Post if self.at != ROOT => true,
            _ => broken != Some(Broken::IndexLatchPerStep),
        }
    }

    /// The key that the way down leads to, and the level.
    pub fn target(&self) -> (u8, u8) {
        match (self.pc, self.split) {
            (Pc::Post, Some(x)) => (x.key, x.level + 1),
            _ => (self.key, 0),
        }
    }

    fn knows(&self, p: u8) -> bool {
        self.at == p
            || matches!(self.pc, Pc::ScanWalk { came_from } if came_from == p)
            || [self.split, self.split_above]
                .iter()
                .flatten()
                .any(|x| x.left == p || x.new == p || x.right == Some(p))
    }

    fn is_writer(&self) -> bool {
        matches!(self.op, Op::Insert | Op::BufferedInsert | Op::Delete)
    }

    fn is_scan(&self) -> bool {
        matches!(self.op, Op::ScanForward | Op::ScanBackward)
    }
}

/// The model: a [`Config`] and the initial state made from it.
pub struct Tree {
    pub config: Config,
}

/// Collects the states that one step of a thread can lead to.
struct Steps<'a> {
    c: &'a Config,
    out: Vec<Action>,
}

impl Steps<'_> {
    fn is(&self, b: Broken) -> bool {
        self.c.broken == Some(b)
    }

    fn one_finish(&self) -> bool {
        self.c.one_finish && !self.is(Broken::SplitRemembersPages)
    }

    /// The thread leaves the page `from` for the page it leads to.
    fn keeps(&self, from: u8, to_the_right: bool) -> u8 {
        let lets_go = match to_the_right {
            true => Broken::LetsGoOfLeftPage,
            false => Broken::LetsGoOfFather,
        };
        if self.c.lazy_merges && !self.is(lets_go) { from } else { NIL }
    }

    fn push(&mut self, what: String, s: State) {
        self.out.push(Action { what, next: Box::new(s) });
    }

    fn fault(&mut self, what: &str, s: &State, i: usize, f: Fault) {
        let mut n = *s;
        n.fault = Some(f);
        self.push(format!("T{i}: {what}: {f:?}"), n);
    }

    /// Thread `i` latches the next page.
    fn step(&mut self, s: &State, i: usize) {
        let t = s.threads[i];
        if t.pc == Pc::Idle {
            return;
        }
        if t.pc == Pc::ScanParked {
            return self.scan_backward(s, i);
        }
        if !s.page(t.at).used {
            return self.fault(
                &format!("latches page {}", t.at),
                s,
                i,
                Fault::FreedPage,
            );
        }
        match t.pc {
            Pc::Idle | Pc::ScanParked => {}
            Pc::Down | Pc::Post => self.descend(s, i),
            Pc::FindRight => self.find_right(s, i),
            Pc::SetPrev => self.set_prev(s, i),
            Pc::ClearFlag => self.clear_flag(s, i),
            Pc::ScanHolds => self.scan_forward(s, i),
            Pc::ScanHop => {
                let mut n = *s;
                self.scan_reads(&mut n, i, t.at, true);
                self.push(format!("T{i}: scan reads page {}", t.at), n);
            }
            Pc::ScanWalk { came_from } => self.scan_walk(s, i, came_from),
            Pc::LinkLate => self.link_late(s, i),
        }
    }

    /// One page of the way down, or to the right.
    fn descend(&mut self, s: &State, i: usize) {
        let t = s.threads[i];
        let p = *s.page(t.at);
        let (key, level) = t.target();
        let mut n = *s;
        let name = if t.pc == Pc::Post { "step 2" } else { "search" };
        let (go, low) = if key >= p.high && !self.is(Broken::NoHighKeyCheck) {
            // The page was split. The link leads to the rest.
            (p.next, p.high)
        } else if p.level > level {
            p.child_for(key)
        } else if p.level < level {
            if self.one_finish() && t.at == ROOT {
                // The two pages were merged, and then lifted into the root.
                next_split(&mut n.threads[i]);
                return self.push(format!("T{i}: step 2: no such split"), n);
            }
            return self.fault(name, s, i, Fault::Unexpected);
        } else {
            return match t.pc {
                Pc::Post => self.post(s, i),
                _ => self.leaf(s, i),
            };
        };
        if go == NIL {
            return self.fault(name, s, i, Fault::Unexpected);
        }
        // Instead of buffering a row, the page above the leaf is as far as
        // this step gets.
        if t.op == Op::BufferedInsert
            && t.pc == Pc::Down
            && p.level == 1
            && key < p.high
        {
            self.buffer(s, i, go);
        }
        n.threads[i].at = go;
        n.threads[i].low = low;
        n.threads[i].held = self.keeps(t.at, key >= p.high);
        self.push(format!("T{i}: {name} for {key}: page {} to {go}", t.at), n);
        // A writer may take over an unfinished split that it comes across.
        if t.is_writer()
            && t.pc == Pc::Down
            && t.split.is_none()
            && p.unfinished
        {
            n.threads[i].split = Some(take_over(self.c, t.at, &p));
            self.push(
                format!(
                    "T{i}: {name} for {key}: page {} to {go}, and will \
                     finish its split",
                    t.at
                ),
                n,
            );
        }
    }

    /// The insert buffer: the leaf isn't in the buffer pool, and the row is
    /// buffered for it while its father is latched. The row counts as being
    /// on the leaf from now on, because whoever reads the leaf merges it
    /// first.
    fn buffer(&mut self, s: &State, i: usize, leaf: u8) {
        let t = s.threads[i];
        let p = s.page(leaf);
        if !p.used
            || s.latched(leaf)
            || p.len() >= self.c.page_size
            // The entry has the primary key in it, so it can't be there.
            || s.set & bit(t.key) != 0
        {
            return;
        }
        // The free bits of a page with the flag are 0.
        if p.unfinished && !self.is(Broken::BufferIgnoresFlag) {
            return;
        }
        let mut n = *s;
        n.set |= bit(t.key);
        n.page_mut(leaf).insert(t.key, NIL);
        n.threads[i] = IDLE;
        self.push(format!("T{i}: buffers row {} for page {leaf}", t.key), n);
    }

    /// The leaf that the key belongs to.
    fn leaf(&mut self, s: &State, i: usize) {
        let t = s.threads[i];
        let p = *s.page(t.at);
        let mut n = *s;
        if t.is_scan() {
            self.scan_reads(&mut n, i, t.at, false);
            return self.push(format!("T{i}: scan reads page {}", t.at), n);
        }
        let there = p.keys & bit(t.key) != 0;
        // The operation takes effect here, unless the page has to be split.
        if there != (s.set & bit(t.key) != 0) {
            n.fault = Some(Fault::WrongAnswer);
        }
        let what = match t.op {
            Op::Search => format!("T{i}: finds {}: {there}", t.key),
            Op::Delete => {
                if there && s.latched(t.at) {
                    return;
                }
                n.set &= !bit(t.key);
                n.page_mut(t.at).retain(!bit(t.key));
                for u in &mut n.threads {
                    u.always_there &= !bit(t.key);
                }
                format!("T{i}: deletes row {} from page {}", t.key, t.at)
            }
            _ if there => format!("T{i}: row {} exists", t.key),
            _ if s.latched(t.at) => return,
            _ if p.len() < self.c.page_size => {
                n.set |= bit(t.key);
                n.page_mut(t.at).insert(t.key, NIL);
                format!("T{i}: inserts row {} in page {}", t.key, t.at)
            }
            _ if n.fault.is_some() => format!("T{i}: finds a full page"),
            _ => return self.split_or_raise(s, i, t.key, NIL),
        };
        let mut done = n;
        self.finish_or_idle(&mut n, i);
        self.push(what.clone(), n);
        if t.is_writer() && t.split.is_none() && p.unfinished {
            done.threads[i].split = Some(take_over(self.c, t.at, &p));
            self.finish_or_idle(&mut done, i);
            self.push(format!("{what}, and will finish its split"), done);
        }
    }

    /// The thread's own operation is done. If it took over a split it goes
    /// on with that.
    fn finish_or_idle(&self, n: &mut State, i: usize) {
        let t = &mut n.threads[i];
        *t = match t.split {
            Some(x) => finishing(x),
            None => IDLE,
        };
    }

    /// A full page `at`: step 1, or the root gets a level more.
    fn split_or_raise(&mut self, s: &State, i: usize, key: u8, child: u8) {
        let t = s.threads[i];
        let free = s.free_pages(self.c.pages);
        if free.is_empty() {
            // No space. A row isn't inserted, and a split stays unfinished.
            let mut n = *s;
            n.abandoned |= t.pc == Pc::Post;
            n.threads[i] = IDLE;
            return self.push(format!("T{i}: out of space"), n);
        }
        for new in free {
            if t.at == ROOT {
                self.raise(s, i, new);
            } else if self.is(Broken::ParentBeforeLink) && t.pc == Pc::Down {
                self.copy_half(s, i, new);
            } else {
                self.split(s, i, key, child, new);
            }
        }
    }

    /// `btr_root_raise_and_insert`: the content of the root moves to a new
    /// page below it. The thread looks at the root again afterwards.
    fn raise(&mut self, s: &State, i: usize, new: u8) {
        let mut n = *s;
        let root = *s.page(ROOT);
        *n.page_mut(new) = root;
        let r = n.page_mut(ROOT);
        r.level += 1;
        r.retain(0);
        r.insert(0, new);
        n.modified(ROOT);
        self.push(format!("T{i}: raises the root to page {new}"), n);
    }

    /// Step 1: `P` and the new page, which nobody knows yet.
    fn split(&mut self, s: &State, i: usize, key: u8, child: u8, new: u8) {
        let t = s.threads[i];
        let mut whole = *s.page(t.at);
        whole.insert(key, child);
        // Any key but the first can become the first one of the new page.
        for first in 1..=self.c.keys {
            if whole.keys & bit(first) == 0
                || whole.keys & below(first) == 0
                || (whole.keys & below(first)).count_ones() > self.c.page_size
                || (whole.keys & from(first)).count_ones() > self.c.page_size
            {
                continue;
            }
            let mut n = *s;
            let (left, mut right) = whole.cut(first, t.at, new);
            right.unfinished &= !self.is(Broken::FlagNotInherited);
            *n.page_mut(t.at) = left;
            *n.page_mut(new) = right;
            n.modified(t.at);
            let x = remember(
                self.c,
                Split {
                    level: whole.level,
                    key: first,
                    left: t.at,
                    new,
                    right: Some(whole.next),
                },
            );
            if t.pc == Pc::Post {
                // The pointer to the split below is on its page now.
                n.threads[i].split_above = Some(x);
                self.posted(&mut n, i);
            } else {
                n.set |= bit(key);
                n.threads[i] = finishing(x);
            }
            self.push(
                format!(
                    "T{i}: step 1: splits page {} at {first}, new page {new}",
                    t.at
                ),
                n,
            );
        }
    }

    /// Steps 2 and 3 in one: `at` is the father of the page that begins at the
    /// key of the split. With the father latched, the thread goes to the page
    /// that ends there. What it finds decides what there is to do, whoever
    /// made that split.
    fn finish(&mut self, s: &State, i: usize) {
        let t = s.threads[i];
        let Some(x) = t.split else { return };
        if s.latched(t.at) {
            return;
        }
        let p = s.page(t.at);
        let mut n = *s;
        // The first child of a page has its pointer.
        let (mut left, _) = p.child_for(x.key - 1);
        while left != NIL && s.page(left).used && s.page(left).high < x.key {
            left = s.page(left).next;
        }
        let l = *s.page(left);
        if left != NIL && !l.used {
            return self.fault("step 2", s, i, Fault::FreedPage);
        }
        if left == NIL || l.high != x.key || !l.unfinished {
            next_split(&mut n.threads[i]);
            return self.push(format!("T{i}: step 2: nothing to do"), n);
        }
        if s.latched(left) {
            return;
        }
        if p.keys & bit(x.key) != 0 {
            return self.fault("step 2", s, i, Fault::PointerClash);
        }
        if p.len() >= self.c.page_size {
            return self.split_or_raise(s, i, x.key, l.next);
        }
        n.page_mut(t.at).insert(x.key, l.next);
        self.posted(&mut n, i);
        self.push(
            format!(
                "T{i}: step 2: page {} points to page {} at {}, page {left} \
                 has no flag",
                t.at, l.next, x.key
            ),
            n,
        );
    }

    /// Step 2: `at` is the father of the new page.
    fn post(&mut self, s: &State, i: usize) {
        if self.one_finish() {
            return self.finish(s, i);
        }
        let t = s.threads[i];
        let Some(x) = t.split else { return };
        let p = s.page(t.at);
        if s.latched(t.at) {
            return;
        }
        let mut n = *s;
        if p.keys & bit(x.key) != 0 {
            // Somebody else was here before.
            if p.child[x.key as usize] != x.new {
                return self.fault("step 2", s, i, Fault::PointerClash);
            }
        } else if p.len() < self.c.page_size {
            n.page_mut(t.at).insert(x.key, x.new);
        } else {
            return self.split_or_raise(s, i, x.key, x.new);
        }
        self.posted(&mut n, i);
        self.push(
            format!(
                "T{i}: step 2: page {} points to page {} at {}",
                t.at, x.new, x.key
            ),
            n,
        );
    }

    /// After step 2.
    fn posted(&self, n: &mut State, i: usize) {
        let Some(x) = n.threads[i].split else { return };
        if self.one_finish() {
            // The page with the flag is latched, too.
            for p in &mut n.pages {
                p.unfinished &= (p.level, p.high) != (x.level, x.key);
            }
            return next_split(&mut n.threads[i]);
        }
        let t = &mut n.threads[i];
        t.held = NIL;
        if self.is(Broken::ParentBeforeLink) && x.level == 0 {
            t.pc = Pc::LinkLate;
            t.at = x.left;
        } else {
            (t.pc, t.at) = match (self.c.prev, x.right) {
                (Prev::Unused, _) => (Pc::ClearFlag, x.left),
                (Prev::Hint, None) => (Pc::FindRight, x.new),
                _ => (Pc::SetPrev, x.new),
            };
        }
    }

    /// `Prev::Hint`: looks which page is right of the new one.
    fn find_right(&mut self, s: &State, i: usize) {
        let t = s.threads[i];
        let next = s.page(t.at).next;
        let mut n = *s;
        n.threads[i].pc = Pc::SetPrev;
        if let Some(x) = &mut n.threads[i].split {
            x.right = Some(next);
        }
        self.push(format!("T{i}: sees that page {}.next is {next}", t.at), n);
    }

    /// `Prev::Hint` and `Exact`: the `prev` link of the page to the right.
    /// With `Hint`, others may have split the new page meanwhile and set the
    /// link to a page further right. Then this moves it back to the left.
    fn set_prev(&mut self, s: &State, i: usize) {
        let t = s.threads[i];
        let Some(x) = t.split else { return };
        let right = match (self.c.prev, x.right) {
            (Prev::Hint, Some(right)) => right,
            _ => s.page(t.at).next,
        };
        let mut n = *s;
        n.threads[i].pc = Pc::ClearFlag;
        n.threads[i].at = x.left;
        if right != NIL {
            if !s.page(right).used {
                return self.fault("sets prev", s, i, Fault::FreedPage);
            }
            if s.latched(right) {
                return;
            }
            n.page_mut(right).prev = t.at;
        }
        self.push(format!("T{i}: sets page {right}.prev = {}", t.at), n);
    }

    /// Step 3: the flag on the page left of the new one.
    fn clear_flag(&mut self, s: &State, i: usize) {
        let t = s.threads[i];
        let Some(x) = t.split else { return };
        let mut n = *s;
        let next = s.page(t.at).next;
        if next == x.new || self.is(Broken::FlagClearedBlindly) {
            if s.latched(t.at) {
                return;
            }
            n.page_mut(t.at).unfinished = false;
            next_split(&mut n.threads[i]);
        } else if next == NIL {
            return self.fault("step 3", s, i, Fault::Unexpected);
        } else {
            n.threads[i].at = next;
        }
        self.push(format!("T{i}: step 3: at page {}", t.at), n);
    }

    /// `ParentBeforeLink`: the upper half is copied to the new page, but the
    /// old page stays as it is.
    fn copy_half(&mut self, s: &State, i: usize, new: u8) {
        let t = s.threads[i];
        let p = *s.page(t.at);
        let first = max_key(p.keys);
        let mut n = *s;
        let mut right = p;
        right.retain(from(first));
        right.prev = t.at;
        right.low = first;
        *n.page_mut(new) = right;
        n.threads[i] = Thread {
            op: t.op,
            key: t.key,
            ..finishing(Split {
                level: 0,
                key: first,
                left: t.at,
                new,
                right: Some(p.next),
            })
        };
        self.push(
            format!("T{i}: copies page {} from {first} to page {new}", t.at),
            n,
        );
    }

    fn link_late(&mut self, s: &State, i: usize) {
        let t = s.threads[i];
        let Some(x) = t.split else { return };
        if s.latched(t.at) {
            return;
        }
        let mut n = *s;
        let p = n.page_mut(t.at);
        p.retain(below(x.key));
        p.high = x.key;
        p.next = x.new;
        // The insert starts again; the rest of the split doesn't matter here.
        n.threads[i] =
            Thread { pc: Pc::Down, op: t.op, key: t.key, at: ROOT, ..IDLE };
        self.push(format!("T{i}: links page {} to {}", t.at, x.new), n);
    }

    /// A scan has latched the leaf `p` and reads its rows. `by_link`: it came
    /// from the neighbour, so every row has to be new.
    fn scan_reads(&mut self, n: &mut State, i: usize, p: u8, by_link: bool) {
        let q = *n.page(p);
        let coupled = !self.is(Broken::ForwardScanLetsGo);
        let t = &mut n.threads[i];
        t.held = NIL;
        let new = if t.op == Op::ScanForward {
            from(t.bound)
        } else {
            below(t.bound)
        };
        if by_link && q.keys & !new != 0 {
            n.fault = Some(Fault::WrongScan);
            return;
        }
        let rows = q.keys & new;
        t.found |= rows;
        if t.op == Op::ScanForward {
            t.bound = q.high;
            if q.next == NIL {
                self.scan_ends(n, i);
            } else if coupled {
                t.pc = Pc::ScanHolds;
                t.at = p;
            } else {
                t.pc = Pc::ScanHop;
                t.at = q.next;
            }
        } else if self.c.prev == Prev::Unused {
            // On to the last page that begins below this one.
            t.bound = t.low;
            if t.bound == 0 {
                self.scan_ends(n, i);
            } else {
                *t = Thread {
                    pc: Pc::Down,
                    key: t.bound - 1,
                    at: ROOT,
                    low: 0,
                    ..*t
                };
            }
        } else {
            if rows != 0 {
                t.bound = min_key(rows);
            }
            t.pc = Pc::ScanParked;
            t.at = p;
            t.stale = false;
        }
    }

    fn scan_ends(&self, n: &mut State, i: usize) {
        let t = n.threads[i];
        if t.always_there & !t.found != 0 {
            n.fault = Some(Fault::WrongScan);
        }
        n.threads[i] = IDLE;
    }

    /// `move_to_next_page`: latches the next page before it lets go of this
    /// one. Or the scan stores its position, lets go, and searches again
    /// later.
    fn scan_forward(&mut self, s: &State, i: usize) {
        let t = s.threads[i];
        let next = s.page(t.at).next;
        let mut n = *s;
        if s.page(next).used {
            self.scan_reads(&mut n, i, next, true);
            self.push(format!("T{i}: scan goes right to page {next}"), n);
        } else {
            self.fault("scan goes right", s, i, Fault::FreedPage);
        }
        let mut n = *s;
        n.threads[i] =
            Thread { pc: Pc::Down, key: t.bound, at: ROOT, low: 0, ..t };
        self.push(format!("T{i}: scan lets go, searches {}", t.bound), n);
    }

    /// `Prev::Hint` and `Exact`: takes the index latch, so that no page can
    /// disappear, and latches the page again. If it hasn't changed, its
    /// `prev` is good to start from. Otherwise the scan searches.
    fn scan_backward(&mut self, s: &State, i: usize) {
        let t = s.threads[i];
        let mut n = *s;
        if t.bound <= 1 {
            self.scan_ends(&mut n, i);
            return self.push(format!("T{i}: scan ends"), n);
        }
        // The last page with keys below the bound (`PAGE_CUR_L`).
        n.threads[i] =
            Thread { pc: Pc::Down, key: t.bound - 1, at: ROOT, low: 0, ..t };
        n.threads[i].stale = false;
        self.push(format!("T{i}: scan searches below {}", t.bound), n);
        if t.stale {
            return;
        }
        if !s.page(t.at).used {
            return self.fault("scan goes left", s, i, Fault::FreedPage);
        }
        let mut n = *s;
        let prev = s.page(t.at).prev;
        if prev == NIL {
            self.scan_ends(&mut n, i);
            self.push(format!("T{i}: scan ends"), n);
        } else {
            n.threads[i].pc = Pc::ScanWalk { came_from: t.at };
            n.threads[i].at = prev;
            self.push(format!("T{i}: scan goes left to page {prev}"), n);
        }
    }

    /// To the right from the `prev` link, up to the neighbour of the page
    /// the scan came from.
    fn scan_walk(&mut self, s: &State, i: usize, came_from: u8) {
        let t = s.threads[i];
        let mut n = *s;
        let next = s.page(t.at).next;
        if next == came_from {
            self.scan_reads(&mut n, i, t.at, true);
            self.push(format!("T{i}: scan reads page {}", t.at), n);
        } else if next == NIL {
            self.fault("scan walks right", s, i, Fault::Unexpected);
        } else {
            n.threads[i].at = next;
            self.push(format!("T{i}: scan walks right to {next}"), n);
        }
    }

    /// `btr_compress`, in one step: the page
    /// `m` right of `l` goes into `l`, if both have the same father.
    /// `into_right`: the other way round. The result is the same but for the
    /// page number.
    ///
    /// Splits needn't be finished first. If the pointer to `m` is missing,
    /// there is none to remove, and the merge undoes the split.
    ///
    /// A lazy merge holds the father and the two pages. It latches nothing
    /// else, so it only merges to the left.
    fn merge(&mut self, s: &State, l: u8, into_right: bool) {
        let lp = *s.page(l);
        let Some(f) = s.father(l) else { return };
        let m = if self.is(Broken::MergeTrustsFather) {
            // The next node pointer, which may not be that of `next`.
            let after = s.page(f).keys & from(lp.low + 1);
            match after {
                0 => return,
                k => s.page(f).child[min_key(k) as usize],
            }
        } else {
            lp.next
        };
        // The high key of the father is where its last child ends.
        if m == NIL
            || (lp.high == s.page(f).high
                && !self.is(Broken::MergeAcrossFathers))
        {
            return;
        }
        let mp = *s.page(m);
        let left_of_l = s.left_of(l).filter(|_| into_right);
        if lp.len() + mp.len() > self.c.page_size
            || self.busy(s, f, l, m)
            || !self.c.lazy_merges && s.latched(mp.next)
            || left_of_l.is_some_and(|k| s.latched(k))
        {
            return;
        }
        let mut n = *s;
        let mut both = lp;
        both.keys |= mp.keys;
        for k in (0..=MAX_KEY).filter(|&k| mp.keys & bit(k as u8) != 0) {
            both.child[k] = mp.child[k];
        }
        if !self.is(Broken::MergeKeepsHighKey) {
            both.high = mp.high;
        }
        both.next = mp.next;
        both.unfinished = mp.unfinished && !self.is(Broken::MergeLosesFlag);
        let (gone, stays) = if into_right { (l, m) } else { (m, l) };
        *n.page_mut(gone) = FREE;
        *n.page_mut(stays) = both;
        if mp.next != NIL {
            // A lazy merge doesn't: nobody reads the number. Here it only
            // keeps states equal that don't differ otherwise.
            n.page_mut(mp.next).prev = stays;
        }
        if let Some(k) = left_of_l {
            n.page_mut(k).next = stays;
        }
        // The node pointer to `m` goes, and the one to `l` leads to the page
        // that stays. Each may be missing.
        if let Some(g) = s.father(m) {
            let g = n.page_mut(g);
            if g.points_to(mp.low, m) {
                g.retain(!bit(mp.low));
            }
        }
        if s.page(f).points_to(lp.low, l) {
            n.page_mut(f).insert(lp.low, stays);
        }
        n.modified(l);
        n.modified(m);
        n.merges_left -= u8::from(n.merges_left != UNLIMITED);
        self.push(format!("merge: page {gone} into page {stays}"), n);
    }

    /// Whether somebody holds a page that a merge of `l` and `m` changes.
    fn busy(&self, s: &State, father: u8, l: u8, m: u8) -> bool {
        s.latched(l)
            || s.latched(m)
            || s.latched(father) && !self.is(Broken::MergeWithoutFather)
    }

    /// Lazy merges: two inner pages with the same father, `l` and the one
    /// right of it, have no room on one page. Some children move from one
    /// to the other, so that `m` begins at another key. This is how an only
    /// child gets a neighbour with the same father.
    fn shift(&mut self, s: &State, l: u8) {
        let lp = *s.page(l);
        let Some(f) = s.father(l) else { return };
        let m = lp.next;
        if lp.level == 0 || m == NIL || lp.high == s.page(f).high {
            return;
        }
        let mp = *s.page(m);
        // An unfinished split has to be finished first. It is found by the key
        // where `m` begins, and that changes here.
        if self.busy(s, f, l, m)
            || lp.unfinished && !self.is(Broken::ShiftIgnoresFlag)
        {
            return;
        }
        let mut both = lp;
        both.keys |= mp.keys;
        for k in (0..=MAX_KEY).filter(|&k| mp.keys & bit(k as u8) != 0) {
            both.child[k] = mp.child[k];
        }
        for first in 1..=self.c.keys {
            let (left, right) = (below(first), from(first));
            if first == mp.low
                || both.keys & bit(first) == 0
                || both.keys & left == 0
                || (both.keys & left).count_ones() > self.c.page_size
                || (both.keys & right).count_ones() > self.c.page_size
            {
                continue;
            }
            let mut n = *s;
            let q = n.page_mut(l);
            (q.keys, q.child) = (both.keys, both.child);
            q.retain(left);
            q.high = first;
            let q = n.page_mut(m);
            (q.keys, q.child) = (both.keys, both.child);
            q.retain(right);
            q.low = first;
            let q = n.page_mut(f);
            if q.points_to(mp.low, m) && !self.is(Broken::ShiftKeepsPointer) {
                q.retain(!bit(mp.low));
                q.insert(first, m);
            }
            n.merges_left -= u8::from(n.merges_left != UNLIMITED);
            self.push(format!("shift: page {m} begins at {first}"), n);
        }
    }

    /// `btr_discard_page` under the exclusive index latch, in one step: the
    /// empty leaf `leaf` goes, and with it all pages above it that have no
    /// other child. Their range goes to the neighbours on the left or on the
    /// right, on all levels to the same side.
    fn remove(&mut self, s: &State, leaf: u8, to_left: bool) {
        let p = *s.page(leaf);
        if leaf == ROOT || p.level > 0 || p.keys != 0 {
            return;
        }
        // From the leaf upwards, up to the first page that has another child.
        // The node pointer to that child may be missing, so it is the range
        // that counts.
        let mut gone = vec![leaf];
        let mut top = leaf;
        let father = loop {
            let Some(f) = s.father(top) else { return };
            let (t, q) = (s.page(top), s.page(f));
            let only_child = if self.is(Broken::RemovalCountsPointers) {
                q.len() == 1
            } else {
                (t.low, t.high) == (q.low, q.high)
            };
            if !only_child {
                break f;
            }
            if f == ROOT {
                return self.remove_all(s, &gone);
            }
            gone.push(f);
            top = f;
        };
        let (t, q) = (*s.page(top), *s.page(father));
        if to_left && t.low == q.low || !to_left && t.high == q.high {
            return; // No neighbour with the same father on this side.
        }
        let mut n = *s;
        for &g in &gone {
            let gp = *s.page(g);
            let left = s.left_of(g);
            if [Some(g), left, Some(gp.next)]
                .iter()
                .flatten()
                .any(|&p| s.latched(p))
            {
                return;
            }
            let relink = !self.is(Broken::RemovalForgetsNext(gp.level));
            *n.page_mut(g) = FREE;
            if let Some(l) = left {
                let l = n.page_mut(l);
                if relink {
                    l.next = gp.next;
                }
                if to_left {
                    l.high = gp.high;
                    l.unfinished = gp.unfinished;
                }
            }
            if gp.next != NIL {
                let r = n.page_mut(gp.next);
                r.prev = left.unwrap_or(NIL);
                if !to_left {
                    // The first node pointer has the key where the page
                    // begins.
                    if r.level > 0 && !self.is(Broken::RemovalKeepsFirstKey) {
                        let child = r.child[r.low as usize];
                        r.retain(!bit(r.low));
                        r.insert(p.low, child);
                    }
                    r.low = p.low;
                }
            }
            n.modified(g);
            if self.is(Broken::RemovalPerLevel) && gone.len() > 1 {
                n.merges_left = 0;
                let what = format!("removes page {g}, and the rest later");
                return self.push(what, n);
            }
        }
        let pointers = n.page_mut(father);
        let has_pointer = q.points_to(t.low, top);
        // A pointer that is missing needn't be changed.
        if to_left {
            if has_pointer && !self.is(Broken::RemovalLeavesPointer) {
                pointers.retain(!bit(t.low));
            }
        } else {
            if q.points_to(t.high, t.next) {
                pointers.retain(!bit(t.high));
            }
            if has_pointer && !self.is(Broken::RemovalLeavesPointer) {
                pointers.insert(t.low, t.next);
            }
        }
        n.merges_left -= u8::from(n.merges_left != UNLIMITED);
        let side = if to_left { "left" } else { "right" };
        self.push(
            format!("removes pages {gone:?}, their range goes {side}"),
            n,
        );
    }

    /// `btr_discard_only_page_on_level`: `gone` are all pages below the root,
    /// which becomes an empty leaf.
    fn remove_all(&mut self, s: &State, gone: &[u8]) {
        if gone.iter().any(|&g| s.latched(g)) {
            return;
        }
        let mut n = *s;
        for &g in gone {
            *n.page_mut(g) = FREE;
            n.modified(g);
        }
        *n.page_mut(ROOT) = Page { used: true, high: INF, ..FREE };
        n.modified(ROOT);
        n.merges_left -= u8::from(n.merges_left != UNLIMITED);
        self.push(format!("removes pages {gone:?}, the tree is empty"), n);
    }

    /// Step 1 without a row, under the exclusive index latch: a page has no
    /// room for the longer key that a removal is going to give it.
    fn make_room(&mut self, s: &State, p: u8) {
        let whole = *s.page(p);
        let Some(&new) = s.free_pages(self.c.pages).first() else { return };
        if p == ROOT || s.latched(p) {
            return;
        }
        for first in 1..=self.c.keys {
            if whole.keys & bit(first) == 0 || whole.keys & below(first) == 0 {
                continue;
            }
            let mut n = *s;
            (*n.page_mut(p), *n.page_mut(new)) = whole.cut(first, p, new);
            n.modified(p);
            n.abandoned = true;
            n.merges_left -= u8::from(n.merges_left != UNLIMITED);
            self.push(format!("makes room: splits page {p} at {first}"), n);
        }
    }

    /// `btr_lift_page_up`: the only child of the root moves into it.
    fn lift(&mut self, s: &State) {
        let root = s.page(ROOT);
        if root.level == 0 || root.len() != 1 || s.latched(ROOT) {
            return;
        }
        let c = root.child[0];
        let p = *s.page(c);
        if p.next != NIL || s.latched(c) {
            return;
        }
        let mut n = *s;
        *n.page_mut(ROOT) = p;
        *n.page_mut(c) = FREE;
        n.modified(ROOT);
        n.modified(c);
        n.merges_left -= u8::from(n.merges_left != UNLIMITED);
        self.push(format!("lifts page {c} into the root"), n);
    }
}

fn take_over(c: &Config, left: u8, p: &Page) -> Split {
    let x =
        Split { level: p.level, key: p.high, left, new: p.next, right: None };
    remember(c, x)
}

/// What a thread remembers of a split.
fn remember(c: &Config, x: Split) -> Split {
    if c.one_finish && c.broken != Some(Broken::SplitRemembersPages) {
        Split { left: NIL, new: NIL, right: None, ..x }
    } else {
        x
    }
}

/// A thread that goes on with step 2 of `x`.
fn finishing(x: Split) -> Thread {
    // Which writer it is doesn't matter any more.
    Thread { pc: Pc::Post, op: Op::Insert, at: ROOT, split: Some(x), ..IDLE }
}

/// `split` is finished; the one above it is next.
fn next_split(t: &mut Thread) {
    *t = match t.split_above {
        Some(x) => finishing(x),
        None => IDLE,
    };
}

const EMPTY: State = State {
    pages: [FREE; MAX_PAGES],
    threads: [IDLE; 3],
    set: 0,
    fault: None,
    ops_left: UNLIMITED,
    merges_left: 0,
    crashes_left: 0,
    abandoned: false,
};

/// The node pointer to a page, and the flag on the page left of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    There,
    /// The pointer is there, but the flag isn't cleared yet.
    ThereWithFlag,
    Missing,
}

/// A tree with these pages: for each level below the root, from the leaves
/// upwards, their lower limits in rising order. Limits of a level are limits
/// of the level below, too.
fn build(levels: &[Vec<(u8, Pointer)>], rows: Keys) -> State {
    let mut s = EMPTY;
    s.set = rows;
    let mut page = ROOT;
    // The pages of the level below: page, limit, and whether to point to it.
    let mut children: Vec<(u8, u8, Pointer)> = vec![];
    let root = vec![(0, Pointer::There)];
    for (level, pages) in levels.iter().chain([&root]).enumerate() {
        let is_root = level == levels.len();
        let first = page + 1;
        let mut here = vec![];
        for (i, &(low, pointer)) in pages.iter().enumerate() {
            let at = if is_root { ROOT } else { first + i as u8 };
            let next = pages.get(i + 1);
            let mut p = Page {
                used: true,
                level: level as u8,
                high: next.map_or(INF, |n| n.0),
                next: next.map_or(NIL, |_| at + 1),
                prev: if i == 0 { NIL } else { at - 1 },
                unfinished: next.is_some_and(|n| n.1 != Pointer::There),
                low,
                ..FREE
            };
            let range = below(p.high) & from(low);
            if level == 0 {
                p.keys = rows & range;
            }
            for &(c, key, pointer) in &children {
                if range & bit(key) != 0 && pointer != Pointer::Missing {
                    p.insert(key, c);
                }
            }
            *s.page_mut(at) = p;
            here.push((at, low, pointer));
            page = page.max(at);
        }
        children = here;
    }
    s.abandoned = s.any_unfinished();
    s
}

/// All trees with `levels` levels below the root whose pages begin at 0 and at
/// keys up to `keys`, with all sets of rows, and with all combinations of
/// missing pointers and flags that the invariants allow. A page may have any
/// number of rows or pointers.
pub fn every_tree(keys: u8, levels: usize, f: &mut impl FnMut(State)) {
    /// What can begin at a key: the pointers to the pages that do, from the
    /// leaf upwards. The first child of a page has its pointer.
    fn columns(levels: usize) -> Vec<Vec<Pointer>> {
        use Pointer::*;
        let mut all = vec![vec![]];
        let mut below = vec![vec![]];
        for _ in 0..levels {
            let with = |last: &[Pointer]| -> Vec<Vec<Pointer>> {
                below
                    .iter()
                    .flat_map(|b: &Vec<Pointer>| {
                        last.iter().map(|&l| {
                            let mut b = b.clone();
                            b.push(l);
                            b
                        })
                    })
                    .collect()
            };
            all.extend(with(&[There, ThereWithFlag, Missing]));
            below = with(&[There, ThereWithFlag]);
        }
        all
    }
    fn next_key(
        columns: &[Vec<Pointer>],
        key: u8,
        keys: u8,
        tree: &mut Vec<Vec<(u8, Pointer)>>,
        f: &mut impl FnMut(State),
    ) {
        if key > keys {
            for rows in 0..1 << keys {
                f(build(tree, rows << 1));
            }
            return;
        }
        for c in columns {
            for (level, &p) in c.iter().enumerate() {
                tree[level].push((key, p));
            }
            next_key(columns, key + 1, keys, tree, f);
            for level in tree.iter_mut().take(c.len()) {
                level.pop();
            }
        }
    }
    let mut tree = vec![vec![(0, Pointer::There)]; levels];
    next_key(&columns(levels), 1, keys, &mut tree, f);
}

impl Tree {
    pub fn new(config: Config) -> Self {
        assert!(config.threads <= 3 && config.keys as usize <= MAX_KEY);
        assert!(config.pages < MAX_PAGES);
        Tree { config }
    }

    /// The state in which a run starts.
    pub fn start(&self) -> State {
        let mut s = EMPTY;
        s.pages[ROOT as usize] = Page { used: true, high: INF, ..FREE };
        let c = &self.config;
        if !c.start_tree.is_empty() {
            let levels: Vec<Vec<_>> = c
                .start_tree
                .iter()
                .map(|l| l.iter().map(|&low| (low, Pointer::There)).collect())
                .collect();
            s = build(&levels, c.start_with.iter().map(|&k| bit(k)).sum());
        }
        for &key in c.start_with.iter().filter(|_| c.start_tree.is_empty()) {
            s.threads[0] =
                Thread { pc: Pc::Down, op: Op::Insert, key, at: ROOT, ..IDLE };
            s = self.run_alone(s, 0);
            assert!(s.fault.is_none() && !s.any_unfinished());
        }
        s.ops_left = self.config.op_limit;
        s.merges_left = self.config.merges;
        s.crashes_left = self.config.crashes;
        s
    }

    /// Lets thread `i` take steps until it is idle, always the last one of
    /// those it can choose from (it takes over splits it comes across).
    pub fn run_alone(&self, mut s: State, i: usize) -> State {
        for _ in 0..200 {
            if s.threads[i].pc == Pc::Idle || s.fault.is_some() {
                return s;
            }
            let mut steps = Steps { c: &self.config, out: vec![] };
            steps.step(&s, i);
            match steps.out.pop() {
                Some(a) => s = *a.next,
                None => return s,
            }
        }
        panic!("thread {i} doesn't come to an end: {s:#?}");
    }

    /// Lets thread 0 finish the split whose flag is on the page `left`.
    pub fn complete(&self, s: &State, left: u8) -> State {
        let mut n = *s;
        n.abandoned = false;
        n.threads[0] = finishing(take_over(&self.config, left, s.page(left)));
        self.run_alone(n, 0)
    }

    pub fn successors(&self, s: &State) -> Vec<Action> {
        let c = &self.config;
        if s.fault.is_some() {
            return vec![];
        }
        let mut steps = Steps { c, out: vec![] };
        for i in 0..c.threads {
            if s.threads[i].pc != Pc::Idle {
                steps.step(s, i);
            }
        }
        // Idle threads are all the same.
        let idle = (0..c.threads).find(|&i| s.threads[i].pc == Pc::Idle);
        if let Some(i) = idle.filter(|_| s.ops_left > 0) {
            let scans = s.threads.iter().filter(|t| t.is_scan()).count();
            for &op in &c.ops {
                let mut t = Thread { pc: Pc::Down, op, at: ROOT, ..IDLE };
                if t.is_scan() {
                    if scans >= c.scans {
                        continue;
                    }
                    t.always_there = s.set;
                    (t.key, t.bound) = match op {
                        Op::ScanForward => (1, 1),
                        _ => (c.keys, c.keys + 1),
                    };
                }
                let keys =
                    if t.is_scan() { t.key..=t.key } else { 1..=c.keys };
                for key in keys {
                    let mut n = *s;
                    n.threads[i] = Thread { key, ..t };
                    n.ops_left -= u8::from(n.ops_left != UNLIMITED);
                    steps.push(format!("T{i}: starts {op:?} {key}"), n);
                }
            }
        }
        // The exclusive index latch waits for everybody who holds it shared.
        if s.merges_left > 0 && c.lazy_merges {
            for (l, _) in s.used() {
                steps.merge(s, l, false);
                steps.shift(s, l);
            }
            steps.lift(s);
        }
        let index_free = c.broken == Some(Broken::MergeWithoutIndexLatch)
            || !s.threads.iter().any(|t| t.holds_index_latch(c.broken));
        if s.merges_left > 0 && index_free && !c.lazy_merges {
            for (l, _) in s.used() {
                steps.merge(s, l, false);
                steps.merge(s, l, true);
                steps.remove(s, l, true);
                steps.remove(s, l, false);
                if c.make_room {
                    steps.make_room(s, l);
                }
            }
            steps.lift(s);
        }
        // A crash. Recovery replays whole mini-transactions, in order, so
        // the pages are as they were after some step, and the threads are
        // gone. An earlier state than this one is covered by a crash there.
        if s.crashes_left > 0 && !s.all_idle() {
            let mut n = *s;
            n.threads = [IDLE; 3];
            n.crashes_left -= 1;
            n.abandoned = true;
            steps.push("crash".into(), n);
        }
        if c.symmetry {
            for a in &mut steps.out {
                *a.next = a.next.canonical(c.threads);
            }
        }
        steps.out
    }
}

/// The names of the properties, for [`Config::only`] and the tests.
pub mod property {
    pub const ANSWERS: &str = "right answers";
    pub const SCANS: &str = "right scans";
    pub const STEPS: &str = "no step meets something unexpected";
    pub const CHAIN: &str = "nothing gets lost";
    pub const POINTERS: &str = "pointers lead to the right page";
    pub const SEARCH: &str = "a search is never too far right";
    pub const PREV: &str = "prev is never too far right";
    pub const FLAG: &str = "a missing pointer has a flag";
    pub const FINISHED: &str = "without a crash nothing stays unfinished";
    pub const TAKEN_OVER: &str = "one writer completes a split";
}
use property::*;

/// Following `next` from the first page of a level gives all its pages, and
/// each begins where the one before ends. So does every row lie on the one
/// leaf that its key belongs to, and the leaves together hold the set.
fn chain(_: &Tree, s: &State) -> bool {
    let mut rows = 0;
    for level in 0..=s.page(ROOT).level {
        let on_level = || s.used().filter(|(_, p)| p.level == level);
        let Some((mut at, _)) = on_level().find(|(_, p)| p.low == 0) else {
            return false;
        };
        let mut n = 1;
        loop {
            let p = s.page(at);
            let range = below(p.high) & from(p.low);
            if p.low >= p.high || p.keys & !range != 0 {
                return false;
            }
            if level == 0 {
                rows |= p.keys;
            } else if p.keys & bit(p.low) == 0 {
                return false; // The first pointer begins where the page does.
            }
            if p.next == NIL {
                if p.high != INF {
                    return false;
                }
                break;
            }
            let q = s.page(p.next);
            if !q.used || q.level != level || q.low != p.high {
                return false;
            }
            at = p.next;
            n += 1;
        }
        if n != on_level().count() {
            return false;
        }
    }
    rows == s.set && s.used().all(|(_, p)| p.level <= s.page(ROOT).level)
}

fn pointers(_: &Tree, s: &State) -> bool {
    s.used().filter(|(_, p)| p.level > 0).all(|(_, p)| {
        (0..=MAX_KEY as u8).filter(|&k| p.keys & bit(k) != 0).all(|k| {
            let c = s.page(p.child[k as usize]);
            c.used && c.level + 1 == p.level && c.low == k
        })
    })
}

/// Neither has the thread a wrong idea of where the page begins.
fn search(tree: &Tree, s: &State) -> bool {
    s.threads
        .iter()
        .filter(|t| matches!(t.pc, Pc::Down | Pc::Post))
        .filter(|t| t.holds_index_latch(tree.config.broken))
        .all(|t| {
            let (key, level) = t.target();
            let p = s.page(t.at);
            // The two pages of a split can be merged and then lifted into the
            // root before the split is finished.
            let lifted = tree.config.one_finish && t.at == ROOT;
            p.used
                && p.low <= key
                && p.low == t.low
                && (p.level >= level || lifted)
        })
}

/// Only the first page of a level has no `prev`. If the links are followed,
/// they lead to a page further left.
fn prev(t: &Tree, s: &State) -> bool {
    s.used().all(|(_, p)| {
        let q = s.page(p.prev);
        (p.prev == NIL) == (p.low == 0)
            && (p.prev == NIL
                || t.config.prev == Prev::Unused
                || (q.used && q.level == p.level && q.low < p.low))
    })
}

/// And the last page of a level has no flag, as nothing is right of it.
fn flag(_: &Tree, s: &State) -> bool {
    s.used().all(|(_, p)| p.next != NIL || !p.unfinished)
        && s.used().filter(|&(i, _)| i != ROOT).all(|(i, p)| {
            s.used().any(|(_, f)| {
                f.level == p.level + 1
                    && f.keys & bit(p.low) != 0
                    && f.child[p.low as usize] == i
            }) || s.left_of(i).is_some_and(|l| s.page(l).unfinished)
        })
}

/// Whether everything holds that is true of the pages alone.
pub fn sound(t: &Tree, s: &State) -> bool {
    s.fault.is_none()
        && [chain, pointers, prev, flag, taken_over].iter().all(|p| p(t, s))
}

/// In a state without running threads, one writer that comes across an
/// unfinished split completes it.
fn taken_over(t: &Tree, s: &State) -> bool {
    if !s.all_idle() || s.fault.is_some() {
        return true;
    }
    s.used().filter(|(_, p)| p.unfinished).all(|(i, p)| {
        let n = t.complete(s, i);
        n.fault.is_none()
            && n.all_idle()
            && n.used().all(|(_, q)| !q.unfinished || q.next != p.next)
            && s.used().filter(|(_, p)| p.unfinished).count()
                > n.used().filter(|(_, p)| p.unfinished).count()
            && chain(t, &n)
            && pointers(t, &n)
            && flag(t, &n)
            || n.abandoned // out of space
    })
}

/// Whether the node pointer of `p` is there.
pub fn posted(s: &State, p: u8) -> bool {
    let q = s.page(p);
    s.used()
        .any(|(_, f)| f.level == q.level + 1 && f.child[q.low as usize] == p)
}

type Condition = fn(&Tree, &State) -> bool;

/// Situations that have to come up in a run that is worth something.
pub const SITUATIONS: [(&str, Condition); 8] = [
    ("the tree has three levels", |_, s| s.page(ROOT).level == 2),
    ("a page is split again before the first pointer is there", |_, s| {
        s.used().any(|(_, p)| {
            p.next != NIL
                && !posted(s, p.next)
                && s.page(p.next).next != NIL
                && !posted(s, s.page(p.next).next)
        })
    }),
    ("the pointer to the later page is there first", |_, s| {
        s.used().any(|(_, p)| {
            p.next != NIL && !posted(s, p.next) && {
                let n = s.page(p.next);
                n.next != NIL && posted(s, n.next) && n.unfinished
            }
        })
    }),
    ("a search is two pages too far left", |_, s| {
        s.threads.iter().any(|t| {
            let p = s.page(t.at);
            t.pc == Pc::Down
                && p.level == 0
                && p.next != NIL
                && s.page(p.next).high <= t.key
        })
    }),
    ("a split looks for the father below the root", |_, s| {
        s.threads.iter().any(|t| t.pc == Pc::Post && t.at != ROOT)
    }),
    ("two threads finish the same split", |_, s| {
        s.threads.iter().enumerate().any(|(i, t)| {
            t.split.is_some_and(|x| {
                s.threads[..i]
                    .iter()
                    .any(|u| u.split.is_some_and(|y| y.new == x.new))
            })
        })
    }),
    ("a crash leaves unfinished splits on two levels", |_, s| {
        s.all_idle()
            && s.used().any(|(_, p)| p.unfinished && p.level == 0)
            && s.used().any(|(_, p)| p.unfinished && p.level > 0)
    }),
    ("a backward scan is past a page that was split meanwhile", |_, s| {
        s.threads.iter().any(|t| {
            t.op == Op::ScanBackward
                && t.pc == Pc::Down
                && s.page(t.at).level == 0
                && s.page(t.at).high < t.bound
        })
    }),
];

impl Model for Tree {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        vec![self.start()]
    }

    fn actions(&self, s: &State, actions: &mut Vec<Action>) {
        actions.extend(self.successors(s));
    }

    fn next_state(&self, _: &State, a: Action) -> Option<State> {
        Some(*a.next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        let mut all = vec![
            Property::always(ANSWERS, |_, s: &State| {
                s.fault != Some(Fault::WrongAnswer)
            }),
            Property::always(SCANS, |_, s: &State| {
                s.fault != Some(Fault::WrongScan)
            }),
            Property::always(STEPS, |_, s: &State| {
                !matches!(
                    s.fault,
                    Some(
                        Fault::FreedPage
                            | Fault::PointerClash
                            | Fault::Unexpected
                    )
                )
            }),
            Property::always(CHAIN, chain),
            Property::always(POINTERS, pointers),
            Property::always(SEARCH, search),
            Property::always(PREV, prev),
            Property::always(FLAG, flag),
            Property::always(FINISHED, |_, s: &State| {
                s.abandoned || !s.all_idle() || !s.any_unfinished()
            }),
            Property::always(TAKEN_OVER, taken_over),
        ];
        if self.config.situations {
            return SITUATIONS
                .map(|(name, c)| Property::sometimes(name, c))
                .to_vec();
        }
        if let Some(only) = self.config.only {
            all.retain(|p| p.name == only);
        }
        all
    }
}
