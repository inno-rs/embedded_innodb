# Models of the engine's concurrent designs

This crate checks the design in
[`docs/design/blink-split.md`](../docs/design/blink-split.md): splitting a
B-tree page with one page latch at a time. It also has the rules for merges in
[`docs/design/page-format.md`](../docs/design/page-format.md#merges). It has no
engine code in it, and the engine doesn't depend on it.

| File | What it is |
|---|---|
| `src/tree.rs` | The model of the tree: pages, threads, crashes. Checked with [Stateright](https://docs.rs/stateright) |
| `src/latches.rs` | A small model of the order in which latches are taken, for deadlocks |
| `src/runs.rs` | The configurations, small and large, and the broken variants |
| `proof/one_level.rs` | A proof about a simplified machine. Checked with [Verus](https://github.com/verus-lang/verus) |

## Three kinds of certainty

They are easily confused, so here is which is which.

1. **The models try every order of steps, but only for small trees.** They find
   most mistakes. They don't show that there are none in larger trees.
2. **The proof holds for any number of pages, keys and threads,** but it is
   about a machine that is simpler than the design.
3. **Neither says anything about the Rust code of the engine.** That code
   doesn't exist yet, and it will need tests of its own.

## How to run them

```sh
cargo test -p spec                       # small trees and all broken variants, about a minute
cargo test -p spec -- --nocapture        # the same, and prints the counterexamples
cargo run --release -p spec              # the larger runs, about seven minutes
cargo run --release -p spec -- crash     # only one of them
cargo test --release -p spec -- --ignored   # merges from all larger trees, seven minutes
```

The larger runs use up to 12 threads. The one with the most states needs 6 GB of
memory.

Verus isn't part of the Cargo build. It needs its
[release](https://github.com/verus-lang/verus/releases) and the Rust toolchain
that this release asks for. The proof was checked with 0.2026.12.20.7c69201, in
four seconds:

```sh
verus spec/proof/one_level.rs            # 23 verified, 0 errors
```

## The model of the tree

**One action is one page latch.** A thread latches a page, reads or changes it,
and lets go, all in one step. This stands for a mini-transaction that latches
one page. In step 1 the new page is changed too, but nobody knows it yet. Where
a latch is held from one step to the next, which only a forward scan does, the
state says so, and nobody can change that page meanwhile.

The index latch isn't a variable. A merge can only happen in states in which no
thread is at a place where it holds the index latch.

There are searches, inserts, inserts through the insert buffer, deletes, and
scans in both directions. A page may be split at any row, not only in the
middle. A writer that comes across an unfinished split may finish it or leave
it. A crash makes all threads disappear and leaves the pages as they are.

**Merges** are one step each, with the exclusive index latch. They happen or not, in
any order, whenever the latch is free:

- Two neighbours with the same father become one page. Either of the two page
  numbers can be the one that stays.
- An empty leaf is removed, together with all pages above it that have no other
  child. The range goes to the left or to the right, wherever the topmost of them
  has a neighbour with the same father. The design prefers the left side. If all
  pages go, the root becomes an empty leaf.
- The only child of the root is lifted into it.
- In some runs, a page is split without a row, by step 1 only. That is how a removal
  makes room for a longer key.

The pages they meet can lack their node pointers, on every level. Merges don't finish
these splits.

### What is checked

| Property | In words |
|---|---|
| right answers | The tree is compared with a plain set of keys. Each search, insert and delete is applied to the set in the same step in which it takes effect in the tree, and must have the same result there |
| right scans | A scan returns every row that was there all the time, in order, and none twice |
| nothing gets lost | `next` leads through all pages of a level, each begins where the one before ends, the first node pointer of a page has the key where the page begins, every row is on the leaf it belongs to, and the leaves together hold exactly the plain set |
| pointers lead to the right page | A node pointer leads to the page of the level below that begins at its key |
| a search is never too far right | The key is never below the lower limit of the page, and the thread knows that limit |
| `prev` is never too far right | In the design nobody follows it, so there this only says that the first page of a level has none, and all others have one |
| a missing pointer has a flag | It is on the page to the left. The last page of a level has none |
| no step meets something unexpected | Nobody latches a freed page, finds the wrong level, or finds another page's pointer in step 2 |
| without a crash nothing stays unfinished | When all threads are idle, no flag is set, unless there was a crash or no space |
| one writer completes a split | From every state with idle threads, a single thread that takes over an unfinished split completes it, and the other properties still hold |

### The runs

All of them passed. Pages hold two rows or pointers, except in `larger-pages` and
`only-children`. The times are from a busy machine.
"Any" means that the number isn't limited: the run ends because there is no new
state.

| Run | Threads | Keys | Operations | Crashes | Merges | Kinds of operations | States | Time |
|---|---|---|---|---|---|---|---|---|
| `splits` | 3 | 4 | any | 0 | 0 | search, insert, delete | 29,382,164 | 109 s |
| `crash` | 2 | 4 | any | 1 | 0 | search, insert, delete | 4,393,170 | 6 s |
| `scans` | 2 | 4 | any | 0 | any | all | 8,266,210 | 8 s |
| `three-writers` | 3 | 5 | 4 | 1 | 0 | insert, delete | 31,038,298 | 49 s |
| `three-everything` | 3 | 5 | 4 | 1 | 1 | all | 18,283,589 | 21 s |
| `two-crashes` | 2 | 5 | 6 | 2 | any | all | 66,931,373 | 58 s |
| `larger-pages` (three rows) | 2 | 6 | 6 | 1 | 1 | all | 45,587,911 | 37 s |
| `only-children` (three rows, three levels) | 2 | 5 | 4 | 1 | any | all | 6,106,821 | 5 s |
| `four-levels` | 2 | 4 | 3 | 1 | 3 | all | 12,126,941 | 10 s |

`splits` and `crash` start with an empty tree, and so does `scans`. The others
start with a few rows. The last two start with a tree in which some fathers have only
one child. Only `four-levels` has splits without a row, and they count as merges.
There are at most 13 pages; if they run out, the split stays unfinished. At most one thread scans at a time. States that differ only in
page numbers or in the order of the threads are counted once. A test compares
this with the full search.

Stateright recognises a state by a 64-bit hash. Two states with the same hash
would hide one of them. With 10⁸ states the chance that this happens at all is
about 1 in 4000.

One test asks whether the interesting situations come up at all: a tree of three
levels, a page that is split again before the first pointer is there, pointers
that are added in the wrong order, two threads that finish the same split,
unfinished splits on two levels after a crash, and others.

### Merges from every tree

The runs above only see the trees that a few operations lead to. For merges, a test
goes further. It makes **every** tree of a given size that has the invariants, with every
set of rows and with every combination of missing pointers and of flags that aren't
cleared yet. From each it takes every possible merge, removal, lift and split without
a row, and checks all invariants of the pages again, also that one writer can complete
the splits that are left. So any number of merges in a row is right for these sizes, and
it doesn't matter how the tree came about.

| Levels | Keys | Trees | Merges | Removals | Most pages in one removal | Runs |
|---|---|---|---|---|---|---|
| 2 | 3 | 512 | 2,304 | 1,271 | 1 | always |
| 3 | 3 | 8,000 | 43,200 | 21,701 | 2 | always |
| 4 | 2 | 1,936 | 7,392 | 4,097 | 3 | always |
| 3 | 4 | 160,000 | 1,152,000 | 540,101 | 2 | `--ignored` |
| 4 | 3 | 85,184 | 487,872 | 236,945 | 3 | `--ignored` |
| 3 | 5 | 3,200,000 | 28,800,000 | 12,924,101 | 2 | `--ignored`, seven minutes |

Here a page may have any number of rows or pointers, and there are no threads. The
effect of a merge on searches and scans is only checked in the runs above.

### Is every split finished?

Stateright has `eventually`, but its documentation says that it is only right
for runs without cycles, and the source says that it can also miss cases where
two runs meet. It has no fairness. So it isn't used here.

Instead a test walks through all states of three small configurations itself: 3
threads with 3 operations, 2 threads with 4, and 2 threads with 3 and a crash.
Because the number of operations is limited, a run that makes progress has to
end. The test checks that **there is no cycle, and that every run ends with idle
threads and, without a crash, with no unfinished split.** This doesn't depend on
fairness. What it doesn't cover is a thread that never gets its turn because
others start new operations forever.

After a crash, a split stays unfinished until a writer comes by. If none does,
it stays that way, and that is fine. The property "one writer completes a split"
says that one is enough.

### Lazy merges

[Merges without the index latch](../docs/design/blink-split.md#merges-without-the-index-latch)
are a second variant of the model (`Config::lazy_merges`, and `Config::one_finish` for
splits that are finished in one step). A thread on its way keeps the page it comes from,
and the state says so. A merge, a shift of node pointers between two inner pages, or a
lift can happen at any time, but only if nobody holds a page that it changes. The index
latch doesn't exist here. All properties are the same.

| Run | Threads | Keys | Operations | Crashes | Merges | States | Time |
|---|---|---|---|---|---|---|---|
| `lazy` | 2 | 4 | any | 1 | any | 27,707,584 | 84 s |
| `lazy-three-threads` | 3 | 4 | 4 | 1 | 2 | 5,522,749 | 19 s |
| `lazy-larger-pages` (three rows) | 2 | 5 | 4 | 1 | any | 7,426,576 | 22 s |
| `lazy-four-levels` | 2 | 4 | 3 | 1 | 4 | 1,368,312 | 4 s |

They have all kinds of operations and start with trees in which some fathers have only one
child. `cargo test` has three smaller ones, and one with the new end of a split and merges
under the index latch. The test that every run comes to an end has two configurations with
lazy merges.

Another test shows that nothing else is needed for only children. From every tree with
up to four levels in which no page is too full (2 to 4 keys, 10,256 trees), it merges,
shifts and lifts until no leaf but the root is empty. That takes at most 13 steps, and all
invariants hold after each. In 8 cases a full father had to be split for a missing
pointer and the model had no page left, so the empty leaf stays.

One action is still a whole mini-transaction, also for the three pages of a merge. This
is right because a merge gets all its latches before it changes anything, and nobody
sees what is in between. Who waits for whom is in the model of the latches.

## The broken variants

A model that can't fail shows nothing. Each of these has one mistake, and the
test wants a counterexample. The same configuration without the mistake passes.

| Mistake | What happens |
|---|---|
| The node pointer is added before the page is linked | The new page is a copy of the upper half, and the old page still has these rows. Somebody who was on the way to the old page deletes a row there. A search through the new pointer still finds it |
| No high key check | A search has read the pointer to a page. The page is split. The search looks at the lower half and doesn't find a row that exists |
| Merge without the exclusive index latch | A search has read the pointer to a page. The page is merged away, and its number is used for a new page further right. The search reads that page and doesn't find a row that exists |
| The index latch is released between the steps | A merge frees the new page between steps 1 and 2. Step 2 then adds a pointer to a freed page |
| The new page doesn't inherit the flag | Two threads split the same page, one after the other. The flag for the first new page is lost, and after a crash nobody would add its pointer |
| Step 3 clears the flag on the page that was split, without looking at `next` | The same, from the other side: the first thread clears the flag that the second one has set |
| A merge loses the flag | After a crash, a page with the flag is merged into its left neighbour, which doesn't take the flag over. The page to the right has no pointer and nothing that says so |
| A merge across fathers | The first child of a father goes to its left neighbour, which has another father. The father still begins at the old key but has no pointer there. A search for that key finds none |
| A merge doesn't take over the high key | A search for a key that moved to the left page goes on to the right from there, and doesn't find the row |
| A merge takes the neighbour from the father and not from `next` | After a crash, a page without a node pointer lies between the two. It isn't in the chain any more, and its rows are lost |
| A removal leaves the pointer in the father | A search latches a freed page |
| A removal doesn't change `next` on the level of the leaves | A forward scan goes on to a freed page |
| The same on the level above | The chain of that level leads to a freed page |
| A removal to the right doesn't give the first pointer there the lower key | A search for a key of the removed range finds no pointer |
| A removal takes "one node pointer" for "only child" | After a crash, the other child has no pointer yet. Its father is removed, and no search finds the rows of that child |
| A removal is one mini-transaction per level | The leaf is gone, and its father still has a pointer to it. A search latches a freed page |
| The insert buffer ignores the flag | A row is buffered for the old page although it belongs on the new one. No search finds it |
| A forward scan lets go of a page before it latches the next | The page it has just read is merged into the next one. The scan reads the same rows again |
| Backward scans follow `prev`, set in a step of its own (the first proposal) | Two splits set the link in the wrong order, so it stays too far left. A merge frees the page it leads to, and the scan latches a freed page |
| The same, but that step also latches the new page | It takes a crash before the link is set, and a second split of the same page. The link then still leads to that page, and nothing says so. A merge frees it |

With lazy merges:

| Mistake | What happens |
|---|---|
| A search lets go of a page before it latches the child | The node pointers move meanwhile, and the search gets to a page that begins after its key |
| A search lets go of a page before it latches the one to the right | That page is merged and freed, and the search latches it |
| A split remembers its page numbers until step 3 | A merge frees one of the pages in between |
| A merge doesn't wait for those who hold the father | The same as with a search that lets go |
| A shift doesn't change the key in the father | A search is led to the wrong page |
| A shift between two pages of an unfinished split | The thread that made the split looks for the old key and finds nothing to do. The flag stays |
| A forward scan lets go of a leaf before it latches the next | It latches a freed page |
| A merge loses the flag | As above |

The mistake with the unfinished split was in the first version of the design. The model
found it.

Without merges, the last two of the first table pass. So the idea of `prev` as a hint is right as
long as no page is ever freed.

## The model of the latches

The pages are empty here. Three threads (four in the large run) take and release
latches in the order in which searches, splits, scans, buffered inserts and
merges do, in every combination. The latches prefer writers, as the engine's do.
There is no deadlock, and a split never holds more than one page that others can
wait for. Four mistakes lead to a deadlock:

- **Allocating the new page reads the segment headers from the root,** as
  `btr_page_alloc` does in 1.0.6. The split holds the leaf and waits for the root.
  A search that keeps the root until it has the leaf waits for the split. If
  searches let go of the root first there is no deadlock, but the split still
  holds two pages.
- **Step 2 asks for the index latch again.** A merge is waiting for it, so the
  second request waits behind the merge, and the merge waits for the first.
- **A backward scan keeps its page while it latches the one to the left.** It
  waits in a circle with a forward scan.
- **A merge looks for the left neighbour of a leaf that it has latched already.** It
  waits in a circle with a forward scan, too. Leaves have to be latched from left to
  right.

That the two models fit together is an argument, not something that is checked:
because a thread never waits for a page while others wait for one it holds, its
work on a page can be seen as one step.

The lazy merges have a list of operations of their own, without the index latch. There
is no deadlock either. A merge latches the father, and then a page and both its neighbours
from left to right. A merge that latches the leaves first and then the father can wait in
a circle with a search. A shift isn't in this model. It takes its latches in the same order
as a merge, on higher levels.

## The proof

`proof/one_level.rs` is a state machine with **one level of pages**. The level
above is reduced to a set of node pointers. There are searches, inserts,
deletes, the three steps of a split, writers that take over a split, and
crashes. A search may begin at *any* pointer at or below its key, not only at
the last one. For any number of pages, keys and threads, in any order of these
steps, Verus has checked that:

- a search is never too far right,
- every key belongs to exactly one page, and every page but the first is the
  right neighbour of another one,
- every row is on the page its key belongs to, and the pages together hold
  exactly the plain set,
- the result of every search is that of the plain set at that moment,
- pointers lead to the page that begins at their key, and a page without one has
  the flag to its left,
- a pointer that is added twice is the same one.

These invariants are inductive: each step keeps them, whatever state it starts
from in which they hold. If the high key check, the inheritance of the flag, the
check in step 3 or one of four other details is taken out of the machine, Verus
rejects the proof. That was tried by hand.

**Not proven:** more than one level, so neither splits of a father nor a new
root; merges; scans; the insert buffer; latches; and that splits are ever
finished. The proof relies on Verus and its solver Z3.

The new rules for merges don't affect the proof, because it has no merges. It wasn't
changed or run again with them.

## What is left out of both

- **Row locks and gap locks.** The design document argues that they fit into
  step 1.
- **The contents of a mini-transaction.** It is one step here. That redo makes
  it one is assumed, as is that a crash keeps a prefix of the log. Whether a
  committed row survives isn't modelled.
- **Merges in detail.** They are one step. Their order of latches is only in the
  model of the latches, and only for one leaf and its neighbours.
- **Bytes.** A page has room for a number of rows, and keys have no length. So the
  model doesn't show that the longer keys of a removal fit, or that the check of the
  space comes before the first change. It only shows that the split that makes room
  leaves a correct tree.
- **The min-rec flag, the free bits of the insert buffer,** and the lists of free
  pages. The model has the key 0 at the left end of a level, and its insert buffer looks
  at the flag itself.
- **Search modes.** Keys are whole numbers, so "the last page that begins below
  5" is a search for 4. The rule for equal keys in the design document isn't
  checked.
- **Delete marks, versions, BLOBs, compressed pages, rows of different sizes.**
- **Trees with more than four levels,** more than 6 keys, or more than 3
  threads. Lazy merges have been checked with at most 5 keys. Trees of four levels come up only in one run with two threads, and in the
  test of merges from every tree.
