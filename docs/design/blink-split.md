# Splitting a page with one page latch at a time

Status: **design, not implemented.** This is step 1 of
[#308](https://github.com/inno-rs/embedded_innodb/issues/308). The sequence
below is modelled and checked in [`spec/`](../../spec/README.md), which also
says what has been checked, what has been proven, and what is only argued here.

Today a split holds the index latch exclusively, and with it every page on the
way from the root to the leaf, the leaf, and both of its neighbours. Here a
split holds the index latch shared and changes one page of the tree at a time,
so searches and other writers go on. The idea is from Lehman and Yao: a page
stores its **high key**, the upper limit of the keys that belong on it. A search
that finds its key at or above the high key knows that the page was split, and
follows `next`.

A few words are used in the same way throughout. `P` is the page that is full,
`N` is the new page, and `R` is the page that was right of `P`. The *father* of
a page is the page above it that has its *node pointer*. The *lower limit* of a
page is where its keys begin. A split is *unfinished* as long as the node
pointer to `N` may be missing.

## The sequence

| Step | Latched exclusively | Change |
|---|---|---|
| 1 | `P` | Fill `N` with the upper part of `P`, its high key, its `next` and its `UNFINISHED` flag. Then give `P` its new high key, set `P.next = N`, set the flag on `P`, and insert the row on the side where it belongs. |
| 2 | the father | Add the node pointer to `N`, unless it is there already. If the father is full, split it by step 1, which adds the pointer in the same step. |
| 3 | the page left of `N` | Clear the flag. Start at `P`, and follow `next` until a page has `next == N`. |

Every step is a mini-transaction of its own. The index latch is held shared from
the search that finds `P` until step 3 has ended. `N` and the pages that manage
the space are latched during step 1 as well. Nobody can wait for `N`, because
nothing leads to it yet.

If the father was split in step 2, that split has a step 2 and a step 3 of its
own. They come after step 3 of the lower one.

A full root is not split. Its content moves to a new page below it, and the root
keeps one pointer to that page. This is one mini-transaction that latches the
root. The thread then looks for its page again from the root, and splits it like
any other.

## What is different from the proposal in the issue

The proposal had the right core: link first, pointer second, and the index latch
shared. Four things in it don't work as written.

### 1. `prev` can't be used as a hint

The proposal sets `R.prev = N` in a step of its own, and says that `prev` may
point too far left in the meantime, which a backward scan can cope with. That is
true as long as no page is ever freed. But pages are merged, under the exclusive
index latch.

Say that `P` is split into `P` and `N`, and then `N` into `N` and `M`, before
the first split has set `R.prev`. The second split sets `R.prev = M`. Then the
first one, which is late, sets `R.prev = N`. Both are finished now, and nothing
says that the link is out of date. Later `N` is merged into `P` and freed. The
merge corrects `M.prev`, because `M` is the right neighbour of `N`. It can't
know about `R`. So `R.prev` leads to a page that is free, or that belongs to
another index by now, and a backward scan follows it.

Making the link exact doesn't help enough. If `N` stays latched while `R` is
changed, no late step can move the link back. That costs a second latch, and
after a crash the same can happen. A crash comes after `N` was linked and before
`R.prev` was set, so `R.prev` still leads to `P`. Then `P` is split again, and
the flag for `N` moves to the new page. That second split is finished, and
nothing on `P` says any more that a link is out of date. A merge frees `P`, and
`R.prev` leads to a free page. The model finds both cases.

**So `prev` is not followed any more, and there is no step for it.** A backward
scan has a better way, and it costs no more than today's.
`move_backward_from_page` already gives up its latch and searches from the root
for each page it moves to. What it lacks is the right key to search for. That
key is the lower limit of the page it comes from, and the scan knows it without
storing it anywhere: it is the key of the node pointer that led to the page, or,
if the scan got there through `next`, the high key of the page before. The scan
searches for the last page that begins below this limit (`PAGE_CUR_L`), and
reads it. If the limit is that of the first page, the scan is over.

`FIL_PAGE_PREV` keeps one meaning: it is `FIL_NULL` on the first page of a level
and only there. `btr_pcur_is_before_first_in_tree`, the compressed page code and
`REC_INFO_MIN_REC_FLAG` rely on that. On other pages step 1 writes `N.prev = P`,
and nobody follows it. (Read-ahead compares it with page numbers, which is only
a guess about what to read.) A merge finds the left neighbour like the scan
does, by its key.

### 2. One flag on `P` isn't enough

Nothing stops another writer from splitting `P` again before the pointer to `N`
is there. `P` then has two right neighbours without a pointer, but only one
flag. Whoever clears it for one of them hides the other. After a crash nobody
would ever add that pointer. The tree would still give right answers, but always
through a detour, and a merge that relies on the pointer would find another
page's.

So the flag means "**my right neighbour** may lack its node pointer". From this
follow two rules that the proposal doesn't have:

- In step 1, `N` takes over the flag that `P` had, because `P`'s former right
  neighbour is now `N`'s.
- Step 3 clears the flag on the page whose `next` is `N`. That need not be `P`
  by then.

The flag also can't be cleared in step 2. It is on another page than the
pointer, so that would take a second latch.

### 3. The insert buffer never sees the high key

`btr_cur_try_insert_to_ibuf` picks the leaf from the node pointers and buffers
the row if the leaf isn't in the buffer pool. If the leaf was split and the
pointer to the new page is missing, the row is buffered for the wrong page.
Later it is merged into that page, above its high key, where no search looks for
it. This is lost data, not a detour.

**A leaf with the flag has its free bits at 0.** `ibuf_insert` then refuses it.
Step 1 already writes the free bits in its mini-transaction. After that, every
function that raises them (`ibuf_update_free_bits_*`) has to look at the flag,
which is on the same page. The descent has to keep the father latched while it
buffers the row, as it does today (`Descent::coupled`). Then the pointer can't
be added, and so the flag can't be cleared, between reading the father and
buffering the row.

### 4. Allocating a page latches the root

In 1.0.6, `btr_page_alloc` calls `btr_root_block_get`, which latches the root
exclusively to read where the file segments are. In step 1 this happens while `P` is
latched. It is a second page that others wait for, and it is latched upwards.
Today's searches keep the father until they have the child. So a search can hold
the root and wait for `P`, while the split holds `P` and waits for the root.
That is a deadlock, and today only the exclusive index latch prevents it.

The segment headers don't change after the index is created. **So they are read
once, by the first search, and kept with the index** (`IndexDef::segs`). A split
has no need for the root. The latches of the space (`fsp` header, segment inodes) are
still taken in step 1. They come after all pages of a tree in the latch order,
and nobody waits for a tree page while holding them.

## Rules for everybody else

**Searches** compare the key with the high key on every level, also when they
look for the father in step 2. Which side an equal key is on depends on the
search mode. `PAGE_CUR_LE` and `PAGE_CUR_G` go right if the key is at or above
the high key. `PAGE_CUR_L` and `PAGE_CUR_GE` go right only if it is above,
because they look for the last record *below* the key. If a backward scan went
right on an equal key, it would come back to the page it came from, forever. A
search may let go of a page before it latches the next one, on the way down and
to the right, because no page can disappear while it holds the index latch.
Keeping the father, as today, is also fine.

**The right end.** `btr_cur_open_at_index_side` has to follow `next` to the end
on every level. The last node pointer may lead to a page that has been split.

**Forward scans** don't hold the index latch, so they must keep a page latched
until they have the next one, as `move_to_next_page` does. The merge then waits
for them. The check that `next.prev` leads back has to go.

**The index latch** is held over several mini-transactions, which is new. It
must be handed on and not taken again. The latch prefers writers, so if a merge
is waiting, a second shared request waits behind it, and the merge waits for the
first. If it were released between the steps instead, a merge could free `N`
before step 2 adds a pointer to it.

**The insert buffer's own tree** follows `prev` in `ibuf_get_volume_buffered`,
with the page to the right latched. It should keep today's split at first, and
so should indexes in the old page formats, which have no high key.

**Merges** take the index latch exclusively, so no split is under way. Their rules
are in [page-format.md](page-format.md#merges), with the
[removal of an only child](page-format.md#removing-an-only-child) step by step.
In short:

- Only neighbours with the same father are merged. The page that stays gets the high
  key, the flag and the `next` of the right one of the two. A page that is lifted into
  the root has no high key any more.
- An empty page that is its father's only child is removed together with all pages
  above it that are only children too, in one mini-transaction. The neighbours on one
  side take over the range, on every level.
- A father never loses its first node pointer, unless it is removed itself. That
  pointer always has the key where the page begins.
- Merges can meet unfinished splits, left by a crash or because there was no space for
  the father. They needn't finish them. The page to the right is always `next`, and
  never the next pointer in the father, and only node pointers that are there are
  changed. If the right page has no pointer yet, the merge just undoes the split.
- A leaf that takes over the flag gets free bits 0.

*Superseded:* the first version of this document let merges join pages with different
fathers. The father then began at a later key, and the limits of its neighbour and of
the pages above had to change with it. It also wanted a merge to finish unfinished
splits on its two pages first. The model was right about both, but the first needs room
for longer keys on pages that may be full, and the second isn't necessary.

**Row locks.** `lock_update_split_right` only needs `P` and `N`: it moves the
locks on the supremum of `P` to that of `N`, and lets the supremum of `P`
inherit the gap before the first row of `N`. So it belongs to step 1 and doesn't
change. The gap between the last row of `P` and the high key is covered by the
supremum of `P`, and the gap from there to the first row of `N` by that row.
This works because an insert and a locking read use the same high key to decide
which page a key belongs to. The high key itself must not be a record that can
be locked. This paragraph is an argument from reading the code. Row locks are
not in the model.

**Saved positions.** A cursor that returns to its page checks the modify clock,
which step 1 increments for `P` and the raise for the root. Otherwise it
searches for its key. That is still right.

**Rows that don't fit after an update** (`btr_cur_pessimistic_update`), and
rollback, split pages while they hold the index latch exclusively. They can use
the same steps in a single mini-transaction, because nobody can wait in a circle
with them.

**`btr_validate_index`** checks today that every page has its pointer and that
`prev` is exact. Under the exclusive index latch it should check this instead:
`next` leads to a page that begins at the high key; all rows are within the
limits; a page without a pointer has the flag on its left neighbour; and `prev`
is `FIL_NULL` on the first page only. The first node pointer of each page has the key
where the page begins, and the last page of a level has no flag.

**Splits to the left** (`Direction::FspDown`) put the new page on the right as
well. For rows that arrive in falling order, `P` keeps only the new row and `N`
gets all others. The pages are as full as today, but each split copies a whole
page.

## After a crash

The redo log is replayed by whole mini-transactions, in the order in which they
were written. So the tree is as it was between two steps. It gives right
answers, and the flag marks every page whose right neighbour may lack a pointer.

Any writer that comes across a flag can finish the split. All it needs is on the
page: the high key is the key of the pointer, and `next` is the page. It does
its own work first, and then steps 2 and 3. Steps 2 and 3 may be done twice, by
different threads at the same time, and in any order with those of other splits.
Step 2 finds the pointer already there. Step 3 clears a flag that is already
clear.

The flag doesn't tell whether the thread that made the split is still at work,
and usually it is. If every writer helped, they would all queue for the father.
An in-memory list of the splits under way, per index, tells them apart: a split
that has the flag but isn't on the list has been left behind. This is only about
speed. The model lets every writer help or not.

If there is no space for the father in step 2, the split stays unfinished, and
the insert has succeeded all the same. Reserving extents in advance
(`fsp_reserve_free_extents`) makes that rare.

## What is always true

With these invariants every step can be understood by itself.

1. **The pages of a level form one chain.** `next` leads to the page whose lower
   limit is this page's high key. The first page begins below all keys, and the
   last one has no high key. So every key belongs to exactly one page of each
   level.
2. **Every row is on the leaf that its key belongs to.**
3. **A node pointer leads to the page that begins at its key.** Splits only move
   the upper end of a page, never the lower one. So a pointer stays right
   however often its page is split.
4. **A search is never too far right.** The key is never below the lower limit
   of the page the search is on. This follows from 1 and 3, and it is why links
   to the right are enough.
   The first pointer of a page has the key where the page begins, so there is one for
   every key of the page.
5. **If a page has no pointer, the page left of it has the flag,** and both have the
   same father. The last page of a level has no flag.
6. **A split holds the latch of one page that others can wait for.** All other
   latches are taken in one order: index latch, then pages from top to bottom
   and from left to right, then the space.

Steps that free pages are the only ones that break 3 and 4 for a thread between
two pages. That is what the index latch is for.

## What it costs

- A high key on every page, about the size of a node pointer key.
- Three mini-transactions for a split instead of one, and a second way down for
  step 2. The way down could begin at the father the search came through,
  because pages don't disappear.
- With endless splits, a search could in theory move right forever. Every step
  to the right needs another split, so this doesn't happen in practice.

## Open questions

1. **Does the page store its lower limit too?** Nothing here needs it. #304
   wants both limits for the prefix that the keys share, and a merge or
   `btr_validate_index` could then find and check everything from the page
   itself.
2. **Where does the high key go?** It must not look like a row to the lock
   system, the page directory or purge. This belongs to step 5 of the issue,
   together with #304.
3. **How do writers tell a split under way from one left behind?** The list
   above is the simplest answer. The alternative is that only writers who have
   to move right help.
