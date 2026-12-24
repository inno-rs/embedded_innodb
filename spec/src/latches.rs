//! Who waits for whom.
//!
//! The model in [`crate::tree`] treats "latch a page, use it, let go" as one
//! step. That is only right if a thread never waits for a second latch while
//! others wait for its first one, or if all of them wait in the same order.
//! Here the pages are empty, and the threads do nothing but take and release
//! latches, one at a time, in the order in which the operations do.
//!
//! There is a root with the leaves `A` and `B`, and `New`, which a split of
//! `A` puts between the two.

use stateright::{Model, Property};

/// What can be latched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Latch {
    /// The index latch.
    Index,
    Root,
    A,
    New,
    B,
    /// The pages that keep track of the space: `fsp`, segment inodes.
    Space,
    /// A bitmap page of the insert buffer, and the insert buffer's tree.
    Ibuf,
}
use Latch::*;

/// One step of an operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Do {
    /// Take it shared.
    S(Latch),
    /// Take it exclusively.
    X(Latch),
    /// Let go of it.
    U(Latch),
}
use Do::*;

/// The operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Program {
    /// A search that lets go of the root before it latches the leaf.
    Search,
    /// The same with a step to the right.
    SearchMovesRight,
    /// Today's search: it latches the leaf and then lets go of the root.
    SearchCrabs,
    /// A split of `A`, steps 1 to 3.
    Split,
    /// A search that buffers a row for the leaf keeps the root meanwhile.
    BufferedInsert,
    ScanForward,
    ScanBackward,
    /// `B` into `A`, under the exclusive index latch, in one
    /// mini-transaction.
    Merge,
    /// *Broken:* `btr_page_alloc` as it is today. It latches the root
    /// exclusively to read where the file segments are, while `A` is
    /// latched.
    SplitReadsRoot,
    /// *Broken:* step 2 asks for the index latch again.
    SplitAsksTwice,
    /// *Broken:* a scan that is going to change rows, and keeps its page
    /// while it latches the left one.
    ScanBackwardCoupled,
    /// *Broken:* a merge that looks for the left neighbour when it has
    /// latched its leaf already.
    MergeLatchesLeftLast,
    /// With lazy merges, nobody needs the index latch. A search keeps each
    /// page until it has the next one.
    LazySearch,
    LazySearchMovesRight,
    /// Step 1, and then steps 2 and 3 in one, with the father and `A`.
    LazySplit,
    LazyBufferedInsert,
    /// `New` with one of its neighbours. It latches the father and all three.
    LazyMerge,
    /// *Broken:* a merge that latches the leaves and then the father.
    LazyMergeFatherLast,
}

impl Program {
    /// The operations of the design.
    pub const DESIGN: [Program; 8] = [
        Program::Search,
        Program::SearchMovesRight,
        Program::SearchCrabs,
        Program::Split,
        Program::BufferedInsert,
        Program::ScanForward,
        Program::ScanBackward,
        Program::Merge,
    ];

    /// The operations with lazy merges. A backward scan is a search for each
    /// page.
    pub const LAZY: [Program; 6] = [
        Program::LazySearch,
        Program::LazySearchMovesRight,
        Program::LazySplit,
        Program::LazyBufferedInsert,
        Program::LazyMerge,
        Program::ScanForward,
    ];

    pub fn steps(self) -> &'static [Do] {
        match self {
            Program::Search => {
                &[S(Index), S(Root), U(Root), S(A), U(Index), U(A)]
            }
            Program::SearchMovesRight => &[
                S(Index),
                S(Root),
                U(Root),
                S(A),
                U(A),
                S(New),
                U(Index),
                U(New),
            ],
            Program::SearchCrabs => {
                &[S(Index), S(Root), S(A), U(Root), U(Index), U(A)]
            }
            Program::Split => &[
                S(Index),
                S(Root),
                U(Root),
                // 1. Nobody else can want `New` yet, so it can be latched in
                // any order.
                X(A),
                X(Space),
                X(New),
                U(Space),
                U(New),
                U(A),
                // 2. and 3.
                X(Root),
                U(Root),
                X(A),
                U(A),
                U(Index),
            ],
            Program::SplitReadsRoot => &[
                S(Index),
                S(Root),
                U(Root),
                X(A),
                X(Root),
                X(Space),
                X(New),
                U(Space),
                U(Root),
                U(New),
                U(A),
                U(Index),
            ],
            Program::SplitAsksTwice => &[
                S(Index),
                S(Root),
                U(Root),
                X(A),
                U(A),
                S(Index),
                X(Root),
                U(Root),
                U(Index),
                U(Index),
            ],
            Program::BufferedInsert => {
                &[S(Index), S(Root), X(Ibuf), U(Ibuf), U(Root), U(Index)]
            }
            Program::ScanForward => &[S(A), S(New), U(A), S(B), U(New), U(B)],
            // It searches for each page, here with a step to the right.
            Program::ScanBackward => &[
                S(Index),
                S(Root),
                U(Root),
                S(B),
                U(Index),
                U(B),
                S(Index),
                S(Root),
                U(Root),
                S(A),
                U(A),
                S(New),
                U(Index),
                U(New),
            ],
            Program::ScanBackwardCoupled => {
                &[S(Index), X(B), X(New), U(Index), U(B), U(New)]
            }
            Program::LazySearch => &[S(Root), S(A), U(Root), U(A)],
            Program::LazySearchMovesRight => {
                &[S(Root), S(A), U(Root), S(New), U(A), U(New)]
            }
            Program::LazySplit => &[
                S(Root),
                X(A),
                U(Root),
                X(Space),
                X(New),
                U(Space),
                U(New),
                U(A),
                X(Root),
                X(A),
                U(A),
                U(Root),
            ],
            Program::LazyBufferedInsert => {
                &[S(Root), X(Ibuf), U(Ibuf), U(Root)]
            }
            Program::LazyMerge => &[
                X(Root),
                X(A),
                X(New),
                X(B),
                X(Space),
                U(Space),
                U(B),
                U(New),
                U(A),
                U(Root),
            ],
            Program::LazyMergeFatherLast => {
                &[X(A), X(New), X(Root), U(Root), U(New), U(A)]
            }
            Program::MergeLatchesLeftLast => {
                &[X(Index), X(New), X(A), X(B), U(B), U(A), U(New), U(Index)]
            }
            // The pages above the leaves can come before or after them, as
            // nobody holds one of them without the index latch. It may meet
            // the pages of a split of long ago in between.
            Program::Merge => &[
                X(Index),
                X(Root),
                X(A),
                X(New),
                X(B),
                X(Space),
                U(Space),
                U(B),
                U(New),
                U(A),
                U(Root),
                U(Index),
            ],
        }
    }
}

/// A thread: its operation, how far it is, and whether it stands in the queue
/// for the next latch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Thread {
    pub program: Program,
    pub at: usize,
    pub waits: bool,
}

impl Thread {
    fn next(&self) -> Option<Do> {
        self.program.steps().get(self.at).copied()
    }

    /// How often the thread holds `latch`, and whether exclusively.
    pub fn holds(&self, latch: Latch) -> (usize, bool) {
        let (mut n, mut x) = (0, false);
        for &d in &self.program.steps()[..self.at] {
            match d {
                S(l) if l == latch => n += 1,
                X(l) if l == latch => (n, x) = (n + 1, true),
                U(l) if l == latch => {
                    n -= 1;
                    x &= n > 0;
                }
                _ => {}
            }
        }
        (n, x)
    }
}

/// `threads` threads, each running one of `programs`, in all combinations.
///
/// The latches prefer writers, as those of the buffer pool do (D18 in
/// `docs/design/buffer-pool.md`) and `tokio`'s, which the index latch is: once
/// somebody waits for a latch exclusively, nobody else gets it shared.
pub struct Latches {
    pub threads: usize,
    pub programs: Vec<Program>,
}

impl Latches {
    fn can_go(state: &[Thread], i: usize) -> bool {
        let others =
            || state.iter().enumerate().filter(|&(j, _)| j != i).map(|x| x.1);
        match state[i].next() {
            None => false,
            Some(U(_)) => true,
            Some(X(l)) => {
                others().all(|t| t.holds(l).0 == 0) && state[i].holds(l).0 == 0
            }
            Some(S(l)) => others()
                .all(|t| !(t.holds(l).1 || t.waits && t.next() == Some(X(l)))),
        }
    }
}

pub const NO_DEADLOCK: &str = "no deadlock";
pub const ONE_PAGE: &str = "a split holds one page that others can wait for";

impl Model for Latches {
    type State = Vec<Thread>;
    /// The thread that takes a step.
    type Action = usize;

    fn init_states(&self) -> Vec<Vec<Thread>> {
        let mut all: Vec<Vec<Thread>> = vec![vec![]];
        for _ in 0..self.threads {
            all = all
                .into_iter()
                .flat_map(|s| {
                    self.programs.iter().filter_map(move |&program| {
                        // The order of the threads doesn't matter.
                        if s.last().is_some_and(|t| t.program > program) {
                            return None;
                        }
                        let mut s = s.clone();
                        s.push(Thread { program, at: 0, waits: false });
                        Some(s)
                    })
                })
                .collect();
        }
        all
    }

    fn actions(&self, state: &Vec<Thread>, actions: &mut Vec<usize>) {
        actions.extend((0..state.len()).filter(|&i| {
            Latches::can_go(state, i)
                || (state[i].next().is_some() && !state[i].waits)
        }));
    }

    fn next_state(
        &self,
        state: &Vec<Thread>,
        i: usize,
    ) -> Option<Vec<Thread>> {
        let mut s = state.clone();
        if Latches::can_go(state, i) {
            s[i].at += 1;
            s[i].waits = false;
        } else {
            s[i].waits = true;
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always(NO_DEADLOCK, |_, s: &Vec<Thread>| {
                s.iter().all(|t| t.next().is_none())
                    || (0..s.len()).any(|i| Latches::can_go(s, i))
            }),
            Property::always(ONE_PAGE, |_, s: &Vec<Thread>| {
                s.iter()
                    .filter(|t| {
                        matches!(
                            t.program,
                            Program::Split | Program::SplitReadsRoot
                        )
                    })
                    .all(|t| {
                        // Until `A` is released, nothing leads to `New`.
                        let known = t.holds(A).0 == 0;
                        [Root, A, B]
                            .into_iter()
                            .chain(known.then_some(New))
                            .filter(|&l| t.holds(l).0 > 0)
                            .count()
                            <= 1
                    })
            }),
        ]
    }
}
