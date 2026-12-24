//! A proof that a search is never too far right and that nothing gets lost,
//! for any number of pages, keys and threads. It is about a simplified
//! machine: **one level** of pages, with the level above reduced to a set of
//! node pointers. See `spec/README.md` for what that leaves out.
//!
//! Checked with Verus; Cargo doesn't build this file.

use verus_state_machines_macros::state_machine;
use vstd::prelude::*;

verus! {

pub struct Page {
    /// The keys of the rows.
    pub rows: Set<nat>,
    /// The lower limit. No transition looks at it, except to say what the
    /// lower limit of a new page is.
    pub low: nat,
    /// The high key, `None` on the last page.
    pub high: Option<nat>,
    pub next: Option<int>,
    /// The page to the right may lack its node pointer.
    pub unfinished: bool,
}

impl Page {
    /// What a thread that has latched the page can see: the key isn't at or
    /// above the high key.
    pub open spec fn below_high(self, key: nat) -> bool {
        match self.high {
            Some(h) => key < h,
            None => true,
        }
    }

    pub open spec fn covers(self, key: nat) -> bool {
        self.low <= key && self.below_high(key)
    }
}

/// A thread on its way to a key. It holds no latch between its steps.
pub struct Search {
    pub key: nat,
    pub at: int,
}

/// A thread that finishes a split.
pub struct Split {
    /// The first key of the new page.
    pub key: nat,
    pub new: int,
    /// Whether step 2 is done.
    pub posted: bool,
}

state_machine!{ one_level {
    fields {
        pub pages: Map<int, Page>,
        /// The node pointers of the level above: first key to page.
        pub pointers: Map<nat, int>,
        /// The threads.
        pub searches: Map<int, Search>,
        pub splits: Map<int, Split>,
        /// The plain set of keys that the tree has to behave like.
        pub set: Set<nat>,
    }

    // ---------------------------------------------------------------- //
    // Steps. Each one latches one page, or the page above, for its
    // duration. Only `split` has a second page, which nobody knows yet.

    init!{
        empty() {
            init pages = Map::empty().insert(0, Page {
                rows: Set::empty(),
                low: 0,
                high: None,
                next: None,
                unfinished: false,
            });
            init pointers = Map::empty().insert(0, 0);
            init searches = Map::empty();
            init splits = Map::empty();
            init set = Set::empty();
        }
    }

    /// A search reads any pointer at or below its key. It need not be the
    /// last one: what comes after it may have been posted since.
    transition!{
        search_starts(t: int, key: nat, pointer: nat) {
            require pre.pointers.dom().contains(pointer);
            require pointer <= key;
            update searches =
                pre.searches.insert(t, Search { key, at: pre.pointers[pointer] });
        }
    }

    /// The key is at or above the high key.
    transition!{
        search_goes_right(t: int) {
            require pre.searches.dom().contains(t);
            let s = pre.searches[t];
            let p = pre.pages[s.at];
            require !p.below_high(s.key);
            assert(p.next is Some) by {
                assert(pre.search_ok(s));
                assert(pre.link_ok(s.at));
            };
            update searches =
                pre.searches.insert(t, Search { at: p.next->0, ..s });
        }
    }

    /// The search looks at the rows. What it finds is what the plain set
    /// says at this moment.
    transition!{
        search_ends(t: int, found: bool) {
            require pre.searches.dom().contains(t);
            let s = pre.searches[t];
            require pre.pages[s.at].below_high(s.key);
            require found == pre.pages[s.at].rows.contains(s.key);
            assert(found == pre.set.contains(s.key)) by {
                assert(pre.search_ok(s));
                assert(pre.rows_ok(s.at));
            };
            update searches = pre.searches.remove(t);
        }
    }

    transition!{
        insert(t: int) {
            require pre.searches.dom().contains(t);
            let s = pre.searches[t];
            let p = pre.pages[s.at];
            require p.below_high(s.key);
            assert(p.rows.contains(s.key) == pre.set.contains(s.key)) by {
                assert(pre.search_ok(s));
                assert(pre.rows_ok(s.at));
            };
            update pages = pre.pages.insert(
                s.at, Page { rows: p.rows.insert(s.key), ..p });
            update set = pre.set.insert(s.key);
            update searches = pre.searches.remove(t);
        }
    }

    transition!{
        delete(t: int) {
            require pre.searches.dom().contains(t);
            let s = pre.searches[t];
            let p = pre.pages[s.at];
            require p.below_high(s.key);
            assert(p.rows.contains(s.key) == pre.set.contains(s.key)) by {
                assert(pre.search_ok(s));
                assert(pre.rows_ok(s.at));
            };
            update pages = pre.pages.insert(
                s.at, Page { rows: p.rows.remove(s.key), ..p });
            update set = pre.set.remove(s.key);
            update searches = pre.searches.remove(t);
        }
    }

    /// Step 1: page `at` is split at `key`. The search of the thread goes on,
    /// so that it can insert its row. (In the design that is part of this
    /// step. Two steps allow more, so the proof covers it.)
    transition!{
        split(t: int, at: int, key: nat, new: int) {
            require pre.pages.dom().contains(at);
            let p = pre.pages[at];
            // The key is that of a row, and not of the first one, so it is
            // inside of the page. The proof needs no more than that.
            require p.low < key;
            require p.below_high(key);
            require !pre.pages.dom().contains(new);
            require !pre.splits.dom().contains(t);
            let left = Page {
                rows: p.rows.filter(|k: nat| k < key),
                high: Some(key),
                next: Some(new),
                unfinished: true,
                ..p
            };
            let right = Page {
                rows: p.rows.filter(|k: nat| k >= key),
                low: key,
                ..p
            };
            update pages = pre.pages.insert(at, left).insert(new, right);
            update splits = pre.splits.insert(
                t, Split { key, new, posted: false });
        }
    }

    /// Another thread takes over a split that it finds unfinished.
    transition!{
        take_over(t: int, at: int) {
            require pre.pages.dom().contains(at);
            let p = pre.pages[at];
            require p.unfinished;
            require !pre.splits.dom().contains(t);
            assert(p.next is Some && p.high is Some) by {
                assert(pre.is_page(at));
                assert(pre.link_ok(at));
            };
            update splits = pre.splits.insert(t, Split {
                key: p.high->0,
                new: p.next->0,
                posted: false,
            });
        }
    }

    /// Step 2. If somebody else has posted the pointer, it is the same one.
    transition!{
        post_pointer(t: int) {
            require pre.splits.dom().contains(t);
            let x = pre.splits[t];
            assert(pre.pointers.dom().contains(x.key)
                ==> pre.pointers[x.key] == x.new) by {
                assert(pre.split_ok(x));
                assert(pre.link_ok(x.new));
                if pre.pointers.dom().contains(x.key) {
                    assert(pre.is_page(pre.pointers[x.key]));
                    assert(pre.link_ok(pre.pointers[x.key]));
                }
            };
            update pointers = pre.pointers.insert(x.key, x.new);
            update splits =
                pre.splits.insert(t, Split { posted: true, ..x });
        }
    }

    /// Step 3: at the page left of the new one, wherever that is by now.
    transition!{
        clear_flag(t: int, at: int) {
            require pre.splits.dom().contains(t);
            let x = pre.splits[t];
            require x.posted;
            require pre.pages.dom().contains(at);
            require pre.pages[at].next == Some(x.new);
            update pages = pre.pages.insert(
                at, Page { unfinished: false, ..pre.pages[at] });
            update splits = pre.splits.remove(t);
        }
    }

    /// The threads are gone, the pages stay.
    transition!{
        crash() {
            update searches = Map::empty();
            update splits = Map::empty();
        }
    }

    // ---------------------------------------------------------------- //
    // What is always true.

    /// `p` is a page of the level. (The invariants are about pages for which
    /// this is written down. With the plain `contains`, the solver would
    /// follow `next` from page to page forever.)
    pub open spec fn is_page(&self, p: int) -> bool {
        self.pages.dom().contains(p)
    }

    /// `next` leads to a page of the level that begins where this one ends.
    #[invariant]
    pub open spec fn links(&self) -> bool {
        &&& self.is_page(0)
        &&& self.pages[0].low == 0
        &&& forall|p: int| #[trigger] self.is_page(p) ==> self.link_ok(p)
    }

    pub open spec fn link_ok(&self, p: int) -> bool {
        let q = self.pages[p];
        &&& q.high is Some <==> q.next is Some
        &&& q.high is Some ==> q.low < q.high->0
        &&& q.next is Some ==> self.pages.dom().contains(q.next->0)
            && self.pages[q.next->0].low == q.high->0
        &&& q.unfinished ==> q.next is Some
    }

    /// Every page but the first is the right neighbour of another one.
    #[invariant]
    pub open spec fn nothing_unlinked(&self) -> bool {
        forall|p: int| #[trigger] self.has_left(p)
    }

    pub open spec fn has_left(&self, p: int) -> bool {
        self.is_page(p) && p != 0 ==> exists|l: int|
            #[trigger] self.is_page(l) && self.pages[l].next == Some(p)
    }

    /// Every key belongs to a page.
    #[invariant]
    pub open spec fn no_gap(&self) -> bool {
        forall|k: nat| #[trigger] self.covered(k)
    }

    pub open spec fn covered(&self, k: nat) -> bool {
        exists|p: int| #[trigger] self.is_page(p) && self.pages[p].covers(k)
    }

    /// And to one only.
    #[invariant]
    pub open spec fn no_overlap(&self) -> bool {
        forall|p: int, q: int| #[trigger] self.is_page(p)
            && #[trigger] self.is_page(q) && p != q
            ==> !self.pages[p].below_high(self.pages[q].low)
                || !self.pages[q].below_high(self.pages[p].low)
    }

    /// Rows are where they belong, and together they are the set.
    #[invariant]
    pub open spec fn rows(&self) -> bool {
        forall|p: int| #[trigger] self.is_page(p) ==> self.rows_ok(p)
    }

    pub open spec fn rows_ok(&self, p: int) -> bool {
        forall|k: nat| #[trigger] self.pages[p].rows.contains(k)
            <==> self.pages[p].covers(k) && self.set.contains(k)
    }

    /// **A search is never too far right.**
    #[invariant]
    pub open spec fn never_too_far_right(&self) -> bool {
        forall|t: int| #[trigger] self.searches.dom().contains(t)
            ==> self.search_ok(self.searches[t])
    }

    pub open spec fn search_ok(&self, s: Search) -> bool {
        self.is_page(s.at) && self.pages[s.at].low <= s.key
    }

    #[invariant]
    pub open spec fn pointers_lead_to_their_page(&self) -> bool {
        &&& self.pointers.dom().contains(0)
        &&& forall|k: nat| #[trigger] self.pointers.dom().contains(k)
            ==> self.is_page(self.pointers[k])
                && self.pages[self.pointers[k]].low == k
    }

    #[invariant]
    pub open spec fn threads_know_their_split(&self) -> bool {
        forall|t: int| #[trigger] self.splits.dom().contains(t)
            ==> self.split_ok(self.splits[t])
    }

    pub open spec fn split_ok(&self, x: Split) -> bool {
        &&& self.is_page(x.new)
        &&& x.new != 0
        &&& self.pages[x.new].low == x.key
        &&& x.posted ==> self.pointers.dom().contains(x.key)
    }

    /// If a page has no pointer, the page left of it says so. This is what
    /// completes a split after a crash.
    #[invariant]
    pub open spec fn missing_pointers_have_a_flag(&self) -> bool {
        forall|l: int| #[trigger] self.is_page(l)
            && self.pages[l].next is Some && !self.pages[l].unfinished
            ==> self.pointers.dom().contains(self.pages[l].high->0)
    }

    // ---------------------------------------------------------------- //
    // The proof: each step keeps all of it.

    #[inductive(empty)]
    fn empty_ok(post: Self) {
        assert(post.is_page(0));
        assert forall|p: int| #[trigger] post.has_left(p) by {}
        assert forall|k: nat| #[trigger] post.covered(k) by {
            assert(post.pages[0].covers(k));
        }
    }

    #[inductive(search_starts)]
    fn search_starts_ok(pre: Self, post: Self, t: int, key: nat, pointer: nat) {
        same_limits(pre, post);
        same_rows(pre, post);
        same_flags(pre, post);
    }

    #[inductive(search_goes_right)]
    fn search_goes_right_ok(pre: Self, post: Self, t: int) {
        same_limits(pre, post);
        same_rows(pre, post);
        same_flags(pre, post);
        let s = pre.searches[t];
        assert(pre.search_ok(s));
        assert(pre.link_ok(s.at));
        assert(post.is_page(pre.pages[s.at].next->0));
    }

    #[inductive(search_ends)]
    fn search_ends_ok(pre: Self, post: Self, t: int, found: bool) {
        same_limits(pre, post);
        same_rows(pre, post);
        same_flags(pre, post);
    }

    #[inductive(insert)]
    fn insert_ok(pre: Self, post: Self, t: int) {
        let s = pre.searches[t];
        assert(pre.search_ok(s));
        same_limits(pre, post);
        one_row(pre, post, s);
        same_flags(pre, post);
    }

    #[inductive(delete)]
    fn delete_ok(pre: Self, post: Self, t: int) {
        let s = pre.searches[t];
        assert(pre.search_ok(s));
        same_limits(pre, post);
        one_row(pre, post, s);
        same_flags(pre, post);
    }

    #[inductive(split)]
    fn split_keeps(
        pre: Self, post: Self, t: int, at: int, key: nat, new: int,
    ) {
        assert(pre.is_page(at));
        split_step(pre, post, t, at, key, new);
    }

    #[inductive(take_over)]
    fn take_over_ok(pre: Self, post: Self, t: int, at: int) {
        same_limits(pre, post);
        same_rows(pre, post);
        same_flags(pre, post);
        assert(pre.is_page(at));
        assert(pre.link_ok(at));
        let new = pre.pages[at].next->0;
        assert(post.is_page(new));
    }

    #[inductive(post_pointer)]
    fn post_pointer_ok(pre: Self, post: Self, t: int) {
        same_limits(pre, post);
        same_rows(pre, post);
        same_flags(pre, post);
        assert(pre.split_ok(pre.splits[t]));
    }

    #[inductive(clear_flag)]
    fn clear_flag_ok(pre: Self, post: Self, t: int, at: int) {
        same_limits(pre, post);
        assert(pre.is_page(at));
        assert(pre.split_ok(pre.splits[t]));
        assert(pre.link_ok(at));
        same_rows(pre, post);
        assert forall|l: int| #[trigger] post.is_page(l)
            && post.pages[l].next is Some && !post.pages[l].unfinished
            implies post.pointers.dom().contains(post.pages[l].high->0) by {
            assert(pre.is_page(l));
        }
    }

    #[inductive(crash)]
    fn crash_ok(pre: Self, post: Self) {
        same_limits(pre, post);
        same_rows(pre, post);
        same_flags(pre, post);
    }
}}

/// Steps that change no row.
proof fn same_rows(pre: one_level::State, post: one_level::State)
    requires
        pre.rows(),
        post.set == pre.set,
        forall|p: int| #[trigger] post.is_page(p) <==> pre.is_page(p),
        forall|p: int| #[trigger] pre.is_page(p) ==> {
            &&& pre.pages[p].low == post.pages[p].low
            &&& pre.pages[p].high == post.pages[p].high
            &&& pre.pages[p].rows == post.pages[p].rows
        },
    ensures post.rows(),
{
    assert forall|p: int| #[trigger] post.is_page(p)
        implies post.rows_ok(p) by {
        assert(pre.is_page(p));
        assert(pre.rows_ok(p));
    }
}

/// Steps that change no flag, and at most add a pointer.
proof fn same_flags(pre: one_level::State, post: one_level::State)
    requires
        pre.missing_pointers_have_a_flag(),
        forall|p: int| #[trigger] post.is_page(p) <==> pre.is_page(p),
        forall|p: int| #[trigger] pre.is_page(p) ==> {
            &&& pre.pages[p].high == post.pages[p].high
            &&& pre.pages[p].next == post.pages[p].next
            &&& pre.pages[p].unfinished == post.pages[p].unfinished
        },
        forall|k: nat| #[trigger] pre.pointers.dom().contains(k)
            ==> post.pointers.dom().contains(k),
    ensures post.missing_pointers_have_a_flag(),
{
    assert forall|l: int| #[trigger] post.is_page(l)
        && post.pages[l].next is Some && !post.pages[l].unfinished
        implies post.pointers.dom().contains(post.pages[l].high->0) by {
        assert(pre.is_page(l));
    }
}

/// What holds as long as no step but `split` changes a limit or a link.
proof fn same_limits(pre: one_level::State, post: one_level::State)
    requires
        pre.links(),
        pre.no_gap(),
        pre.no_overlap(),
        pre.nothing_unlinked(),
        forall|p: int| #[trigger] post.is_page(p) <==> pre.is_page(p),
        forall|p: int| #[trigger] pre.is_page(p) ==> {
            &&& pre.pages[p].low == post.pages[p].low
            &&& pre.pages[p].high == post.pages[p].high
            &&& pre.pages[p].next == post.pages[p].next
            &&& post.pages[p].unfinished ==> pre.pages[p].unfinished
        },
    ensures
        post.links(),
        post.no_gap(),
        post.no_overlap(),
        post.nothing_unlinked(),
{
    assert(pre.is_page(0) && post.is_page(0));
    assert forall|p: int| #[trigger] post.is_page(p) implies post.link_ok(p) by {
        assert(pre.is_page(p));
        assert(pre.link_ok(p));
        if pre.pages[p].next is Some {
            assert(pre.is_page(pre.pages[p].next->0));
            assert(post.is_page(pre.pages[p].next->0));
        }
    }
    assert forall|p: int, q: int| #[trigger] post.is_page(p)
        && #[trigger] post.is_page(q) && p != q
        implies !post.pages[p].below_high(post.pages[q].low)
            || !post.pages[q].below_high(post.pages[p].low) by {
        assert(pre.is_page(p) && pre.is_page(q));
    }
    assert forall|k: nat| #[trigger] post.covered(k) by {
        assert(pre.covered(k));
        let p = choose|p: int| #[trigger] pre.is_page(p)
            && pre.pages[p].covers(k);
        assert(post.is_page(p) && post.pages[p].covers(k));
    }
    assert forall|p: int| #[trigger] post.has_left(p) by {
        if post.is_page(p) && p != 0 {
            assert(pre.is_page(p));
            assert(pre.has_left(p));
            let l = choose|l: int| #[trigger] pre.is_page(l)
                && pre.pages[l].next == Some(p);
            assert(post.is_page(l));
        }
    }
}

/// `insert` and `delete` change one row on the page that it belongs to. No
/// other page covers the key.
proof fn one_row(pre: one_level::State, post: one_level::State, s: Search)
    requires
        pre.search_ok(s),
        pre.pages[s.at].below_high(s.key),
        pre.rows(),
        pre.no_overlap(),
        forall|p: int| #[trigger] post.is_page(p) <==> pre.is_page(p),
        forall|p: int| p != s.at && #[trigger] pre.is_page(p)
            ==> post.pages[p] == pre.pages[p],
        post.pages[s.at].low == pre.pages[s.at].low,
        post.pages[s.at].high == pre.pages[s.at].high,
        forall|k: nat| k != s.key ==> (#[trigger] post.set.contains(k)
            <==> pre.set.contains(k)),
        forall|k: nat| k != s.key
            ==> (#[trigger] post.pages[s.at].rows.contains(k)
                <==> pre.pages[s.at].rows.contains(k)),
        post.pages[s.at].rows.contains(s.key)
            <==> post.set.contains(s.key),
    ensures post.rows(),
{
    assert forall|p: int| #[trigger] post.is_page(p) implies post.rows_ok(p) by {
        assert(pre.is_page(p));
        assert(pre.rows_ok(p));
        assert(pre.is_page(s.at));
        assert(p != s.at ==> !pre.pages[p].covers(s.key));
    }
}

proof fn split_step(
    pre: one_level::State,
    post: one_level::State,
    t: int,
    at: int,
    key: nat,
    new: int,
)
    requires
        pre.invariant(),
        one_level::State::split(pre, post, t, at, key, new),
    ensures post.invariant(),
{
    let p = pre.pages[at];
    assert(pre.is_page(at));
    assert(pre.link_ok(at) && pre.rows_ok(at));
    assert(!pre.is_page(new) && pre.is_page(0) && post.is_page(0));
    assert(post.is_page(at) && post.is_page(new));
    assert forall|q: int| q != new implies
        (#[trigger] post.is_page(q) <==> pre.is_page(q)) by {}
    assert(post.links()) by {
        assert forall|q: int| #[trigger] post.is_page(q)
            implies post.link_ok(q) by {
            if q != new {
                assert(pre.is_page(q));
                assert(pre.link_ok(q));
            }
        }
    }
    assert(post.no_overlap()) by {
        assert forall|a: int, b: int| #[trigger] post.is_page(a)
            && #[trigger] post.is_page(b) && a != b
            implies !post.pages[a].below_high(post.pages[b].low)
                || !post.pages[b].below_high(post.pages[a].low) by {
            let a0 = if a == new { at } else { a };
            let b0 = if b == new { at } else { b };
            assert(pre.is_page(a0) && pre.is_page(b0));
            assert(pre.link_ok(a0) && pre.link_ok(b0));
        }
    }
    assert(post.no_gap()) by {
        assert forall|k: nat| #[trigger] post.covered(k) by {
            assert(pre.covered(k));
            let q = choose|q: int| #[trigger] pre.is_page(q)
                && pre.pages[q].covers(k);
            assert(post.is_page(q));
            assert(post.pages[q].covers(k) || post.pages[new].covers(k));
        }
    }
    assert(post.nothing_unlinked()) by {
        assert forall|q: int| #[trigger] post.has_left(q) by {
            if q == new {
                assert(post.pages[at].next == Some(new));
            } else if post.is_page(q) && q != 0 {
                assert(pre.is_page(q));
                assert(pre.has_left(q));
                let l = choose|l: int| #[trigger] pre.is_page(l)
                    && pre.pages[l].next == Some(q);
                assert(post.is_page(l));
                assert(post.pages[l].next == Some(q)
                    || post.pages[new].next == Some(q));
            }
        }
    }
    assert(post.rows()) by {
        assert forall|q: int| #[trigger] post.is_page(q)
            implies post.rows_ok(q) by {
            if q != new {
                assert(pre.is_page(q));
                assert(pre.rows_ok(q));
            }
        }
    }
    assert(post.never_too_far_right()) by {
        assert forall|u: int| #[trigger] post.searches.dom().contains(u)
            implies post.search_ok(post.searches[u]) by {
            assert(pre.search_ok(pre.searches[u]));
        }
    }
    assert(post.pointers_lead_to_their_page()) by {
        assert forall|k: nat| #[trigger] post.pointers.dom().contains(k)
            implies post.is_page(post.pointers[k])
                && post.pages[post.pointers[k]].low == k by {
            assert(pre.is_page(pre.pointers[k]));
        }
    }
    assert(post.threads_know_their_split()) by {
        assert forall|u: int| #[trigger] post.splits.dom().contains(u)
            implies post.split_ok(post.splits[u]) by {
            if u != t {
                assert(pre.split_ok(pre.splits[u]));
            }
        }
    }
    assert(post.missing_pointers_have_a_flag()) by {
        assert forall|l: int| #[trigger] post.is_page(l)
            && post.pages[l].next is Some && !post.pages[l].unfinished
            implies post.pointers.dom().contains(post.pages[l].high->0) by {
            assert(pre.is_page(if l == new { at } else { l }));
        }
    }
}

fn main() {}

} // verus!
