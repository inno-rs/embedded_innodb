# Splitting a page under the shared index latch

Status: **inserts can split this way in the prefix format, and purge and rollback merge
pages without the exclusive index latch**
([page-format.md](page-format.md)). This is the default since the benchmarks of
[#341](https://github.com/inno-rs/inno-rs/issues/341), and `INNODB_PAGE_SPLIT=old`
turns it off. The code is in [`btr0blink.rs`](../../src/btr/btr0blink.rs), and
[what is implemented](#what-is-implemented) says what is still missing. This is steps 1,
6 and 8 of [#308](https://github.com/inno-rs/inno-rs/issues/308). The sequence
below is modelled and checked in [`spec/`](../../spec/README.md), which also
says what has been checked, what has been proven, and what is only argued here.
[Merges without the index latch](#merges-without-the-index-latch) have a section of
their own.

The old split holds the index latch exclusively, and with it every page on the
way from the root to the leaf, the leaf, and both of its neighbours. Here a
split holds the index latch shared and latches only the pages that it changes,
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
| 2 | the father, then the page left of `N` | Add the node pointer to `N`, and clear the flag. If the father is full, split it by step 1, which adds the pointer in the same step. |

Each step is a mini-transaction of its own. The index latch is held shared from
the search that finds `P` until step 2 has ended. `N` and the pages that manage
the space are latched during step 1 as well. Nobody can wait for `N`, because
nothing leads to it yet.

Step 2 remembers no page numbers, only the level and the key where `N` begins.
[A split is finished in one step](#a-split-is-finished-in-one-step) says how it finds the
two pages and why. If the father was split, that split has a step 2 of its own, which
comes next.

A full root is not split. Its content moves to a new page below it, and the root
keeps one pointer to that page. This page is then split in the same mini-transaction.
The root stays latched exclusively until the end, and it is the only way to the two new
pages. So for everybody else, nothing happens between the raise and the split.

**The order of latches** is the index latch, then pages from top to bottom and from left
to right, then the space. Step 2 goes from the father to the child that the node pointer
leads to, and from there to the right until it is on the page left of `N`. On the way it
latches the next page before it lets go of the last one. So for a moment it holds the
father and two pages of the level below. Usually the first child is the right one, and
there are only two pages.

## What is implemented

- An insert that finds its leaf full searches again with the latch mode
  `BTR_MODIFY_SPLIT`: the leaf exclusively, and the index latch shared until the split is
  finished (`Mtr::commit_to_savepoint` hands it on). `btr_blink_split` is step 1, and
  `btr_blink_finish` is step 2.
- An insert whose search has to go right from a page with the flag finishes that split
  after its own work, see [after a crash](#after-a-crash). It does so with both values of
  `INNODB_PAGE_SPLIT`. Updates, deletes and searches don't.
- A search that latches a leaf again in a stronger mode has to look at the level again if
  the leaf is the root. Under the shared index latch, somebody can have raised it.
- With the same setting, purge and rollback delete a row under the latch of its leaf, and
  then merge pages in steps, see [when to merge](#when-to-merge).
- Updates that don't fit on their page or make a merge worth trying, the insert buffer's
  own tree, and deletes of rows with externally stored columns still take the index latch
  exclusively, and merge pages under it. So do inserts that turn out to be updates of a
  deleted row, and all splits with `INNODB_PAGE_SPLIT=old`. When they have the latch, no
  split is under way, but they can meet one that was left behind. Such a split in one
  mini-transaction puts the new page on the right too, because the page may lack the node
  pointer that leads to its left neighbour.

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
key is the lower limit of the page it comes from. No page stores it, but the search
that led to the page has seen it: it is the key of the node pointer that it followed, or,
if it had to go right on the leaf level, the high key of the page before. A backward scan
keeps it in `BtrCur::low`. The scan searches for the last page that begins below this
limit (`PAGE_CUR_L`), and reads it. If the page is the first one, the scan is over.

A scan that went forwards and then turns round doesn't know the limit, because
`move_to_next_page` doesn't keep it. It first searches for the row it stands before,
which gives it the limit. That is one more search, once
([page-format.md](page-format.md#backward-scans-and-who-follows-prev)).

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
follow two rules that the proposal doesn't have (it had a third step, which cleared
the flag):

- In step 1, `N` takes over the flag that `P` had, because `P`'s former right
  neighbour is now `N`'s.
- The flag is cleared on the page whose `next` is `N`. That need not be `P`
  by then.

The flag is on another page than the pointer. Clearing it together with adding the
pointer takes a second latch, but then there is no state in which the pointer is there
and the flag too.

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
and nobody waits for a tree page while holding them. (Step 2 allocates a page for a
full father while it holds the father and the child. That is the same order.)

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

**Merges** take the index latch exclusively, so no split is under way. The steps
are those of [merging and shifting](#merging-and-shifting), and the rules behind them are
in [page-format.md](page-format.md#merges). In short:

- Only neighbours with the same father are merged. The page that stays gets the high
  key, the flag and the `next` of the right one of the two. A page that is lifted into
  the root has no high key any more.
- An empty page is merged like any other. If it is its father's only child, the father gets
  another one first, see [merging and shifting](#merging-and-shifting).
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
searches for its key. That is still right. (A position before the first or behind the last
record is always searched, because records can come there without a change of the clock.) It
must not wait for the latch of the page,
which can belong to another index by now: purge holds a leaf there at that time.

**Rows that don't fit after an update** (`btr_cur_pessimistic_update`), and
rollback, still split pages while they hold the index latch exclusively. They do
it in a single mini-transaction, because nobody can wait in a circle with them.

**`btr_validate_index`** checks today that every page has its pointer and that
`prev` is exact. Under the exclusive index latch it should check this instead:
`next` leads to a page that begins at the high key; all rows are within the
limits; exactly the pages without a pointer have the flag on their left neighbour; and `prev`
is `FIL_NULL` on the first page only. The first node pointer of each page has the key
where the page begins, and the last page of a level has no flag.

**Splits to the left** (`Direction::FspDown`) put the new page on the right as
well. For rows that arrive in falling order, `P` keeps only the new row and `N`
gets all others. The pages are as full as today, but each split copies a whole
page.

## Merges without the index latch

Status: **implemented**, unless `INNODB_PAGE_SPLIT` is `old` (`btr_merge_in_steps` in
[`btr0merge.rs`](../../src/btr/btr0merge.rs)). It is for indexes in the prefix format only. The rules are checked in [`spec/`](../../spec/README.md), where they
are called *lazy merges*.

So far, the index latch has one task: while a thread knows the number of a page and
holds no latch on it, the page must not disappear. The idea is to have no such threads.

> **Nobody uses a page number without holding the latch of the page it was read from.**

Then a page can be freed as soon as the last pointer to it is gone, in the same
mini-transaction. Whoever could have read that pointer still holds the page it was on,
and the merge waits for that. There are no pages that are marked as deleted, nothing has
to be freed later, and the pages look the same as before on disk.

### Who keeps which latch

- **Searches** keep a page, shared, until they have latched the child or the page to the
  right. On the way down, today's engine does that already (`Descent::coupled`).
- **Forward scans** keep a leaf until they have the next one, as they do today. **Backward
  scans** search from the root for each page.
- **Step 1 of a split** latches the page and the new one, as above.
- **Step 2 of a split** latches the father and a child, as above, and knows no page
  numbers. See the next section.
- **A saved position** has a page number without a latch. It is only used if the modify
  clock is the same, so freeing a page has to increment its clock, as today.

The order of latches is from top to bottom, then from left to right, then the space.
Nobody goes up while holding a page. The index latch isn't needed by any of them. What
still needs it exclusively, such as dropping or checking an index, can go on using it, and
then the others have to take it shared as long as there is such a user. Today there are
still several, so the steps of a merge take it shared.

### A split is finished in one step

The first version of the sequence had three steps: add the pointer, then clear the flag in a
mini-transaction of its own. The thread had to remember the numbers of `P` and `N` until the
end. A merge without the index latch could free both. It isn't enough to look whether the number still leads to a page:
it can have been used again, even for a new split at the same key.

So the thread remembers only the level and the key where `N` begins. To finish:

1. Search from the root for the page on the level above that the key belongs to, and
   latch this father exclusively. If the root is lower than that level, there is
   nothing to do, because the pages were merged and lifted.
2. Take the last node pointer below the key, and go down. Go right until a page has a
   high key that isn't below the key, and latch it exclusively. This is `L`.
3. If the high key of `L` is the key and `L` has the flag, add the pointer to `L.next` to the
   father, and clear the flag. Otherwise there is nothing to do. If the father is
   full, step 1 splits it in the same mini-transaction, and its own split is finished
   later in the same way. A full root first gets a level more, as above.

What the thread finds on `L` is true at this moment, whoever made the split. So it doesn't
matter how many threads try to finish the same one. This costs a second page latch that
others can wait for, the father's. In return there is one mini-transaction less, and the
state in which the pointer is there but the flag isn't cleared doesn't exist any more.

This also works while merges still take the index latch, and the model has a run for it.

### Merging and shifting

There are three operations. Each is a mini-transaction and a correct tree by itself.

**Merge.** Father `F`, `L`, and `M = L.next`, which must have the same father. That is so if the
high key of `L` isn't that of `F`.

1. Search for `F`, keep each page until the next one is latched, and latch `F` exclusively.
2. Latch `L` exclusively, then `M`. The code doesn't know yet whether the small page will
   be `L` or `M`, so it latches the page before it, the page itself and the next one, as far
   as they have the same father. The page numbers come from `F` and from `L.next`, so
   nothing can change them meanwhile. Check again that the merge makes sense and fits.
3. Move the rows of `M` to `L`. `L` takes over the high key, the flag and the `next` of `M`.
   Remove the pointer to `M` from `F`, if it is there. Move the row locks, and lower the
   free bits of `L`. If `L` has the flag now, they are 0.
4. Free `M`.

The merge always goes to the left, also if `L` is the empty one. So nobody needs the page
before `L`, or the one after `M`, and `L` begins where it began before.

**Shift.** `L` and `M` are inner pages as above, but have no room on one page. Move one or more
node pointers from one to the other. The key where `M` now begins becomes the high key of
`L`, and in `F` the pointer to `M` gets this key. `L` must not have the flag: an unfinished
split is found by the key where `M` begins, so it has to be finished before that changes.
If `F` has no room for the new key, leave everything as it is.

**Lift.** If the root has only one child and that has no `next`, its content moves into the root.
Both are latched exclusively.

**Only children need no code of their own.** Take an empty leaf that is the only child of its
father, and go up to the topmost page that is an only child too, or to the father of
the leaf if there is none. That page has a neighbour with the same father. Merge the two,
or, if they don't fit, shift one pointer to it. Now the page below isn't an only child any
more, and the same is done one level lower, until the leaf can be merged. This replaces the
[removal of an only child](page-format.md#removing-an-only-child), which has to change up to
three pages on every level at once. The pages there also need room for longer keys on every
level. Here only `F` needs it, and only for a shift.

### When to merge

A delete removes its row under the latch of the leaf, also if it is the last row. **So there
are empty leaves in the tree.** If the leaf is nearly empty, the thread that has deleted the
row commits and then tries to merge, with the key of the leaf. Each merge, shift or lift
is a mini-transaction of its own, and looks at the pages again.

- Only pages that are empty or together at most three quarters full are merged. Otherwise
  the next insert splits them again.
- Not every delete from a small leaf tries a merge. A try costs a search and up to four
  exclusive latches, and with that limit most of them were in vain: two neighbours that
  shrink evenly fit together only when each fills 3/8 of a page. So a delete tries if less
  than 3/8 are left and it has begun another sixteenth of the page, or if the leaf is empty
  now (`btr_merge_worth_trying`). In random deletes of 50-byte rows, purge then tried 340
  times instead of 9,009 to free the same 140 pages. With large rows it saves less. In
  between, the tree has a few percent more pages, 18 % in the worst case measured. Deletes
  under the exclusive index latch do the same.
- An update that makes a row shorter follows the same rule, except that it never empties a
  leaf. If a merge is worth trying, it is done under the exclusive index latch, also when
  deletes merge in steps. All other updates that fit on their leaf don't need that latch.
- After a merge, the same is done for `F`.
- If a crash comes between the delete and the merge, the leaf stays small or empty until
  a later delete on it tries again, or until a neighbour is merged with it.

Two ideas aren't implemented, because only benchmarks can tell whether they are worth it:

- A list in memory of the leaves to merge, for a thread of its own. Purge is
  already a thread of its own.
- While `F` is latched exclusively, no search gets past it. The merge could read `L` and `M`
  into the buffer pool before, and give up instead of waiting if one of them is busy.

### What it gives up

- A page is freed a little later than under the index latch, and after a crash possibly much
  later. Until then, scans read empty leaves.
- Neighbours with different fathers aren't merged, as with the index latch.
- A search that waits for a leaf keeps the father's latch. If the father is wanted
  exclusively at that time, others wait behind it. This is the price for not having any
  pages that are marked as deleted. It is the same today on the way down.
- A split that is being finished holds two pages that others can wait for, and not one. A
  merge holds up to four, but for that nobody waits for the whole index.

### What else was considered

**Only removing empty pages,** as PostgreSQL does. There, searches let go of a page before they
latch the next one, so a deleted page has to stay until nobody can be on the way to it.
That takes a mark on the page, a number that says when it may be used again, somebody who
frees it later, and a rule for everyone who gets there. PostgreSQL never moves rows to the
left. Here that costs nothing extra, and `btr_compress` has the code. As a first step, one can
still merge only if one of the two is empty. The latches and the steps are the same.

**Keeping the index latch shared, and freeing pages under a short exclusive one.** It has the
same marks on pages, and the exclusive latch still waits for everybody.

## After a crash

The redo log is replayed by whole mini-transactions, in the order in which they
were written. So the tree is as it was between two steps. It gives right
answers, and the flag marks every page whose right neighbour may lack a pointer.

Any writer that comes across a flag can finish the split. All it needs is on the
page: the high key is the key of the pointer, and `next` is the page. It does
its own work first, and then step 2. Step 2 may be done twice, by different threads at
the same time, and in any order with those of other splits. Whoever comes second finds
the flag cleared, or the page gone, and does nothing.

The flag doesn't tell whether the thread that made the split is still at work,
and usually it is. If every writer helped that sees a flag, they would all queue for the
father. **So only an insert helps that has to go right** because the pointer is missing.
While the split is under way, that is rare, because it needs a search between
the two steps for a key on the new page. For a split that was left behind it is the next
insert that belongs on the new page. If there is none, nobody needs the pointer much:
searches take one step more, and the insert buffer isn't used for the page to the left.
An insert finishes one split, the one lowest in the tree that it met.

If there is no space for the father in step 2, the split stays unfinished, and
the insert has succeeded all the same. A later insert tries again. Reserving extents in advance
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
6. **All latches are taken in one order:** index latch, then pages from top to bottom
   and from left to right, then the space. Step 1 holds one page that others can wait for.
   Step 2 holds the father and one page below it, or two for a moment. A merge holds the
   father and up to three pages below it. When the root is
   raised, it stays latched, and nobody can wait for the pages below it.

Steps that free pages are the only ones that break 3 and 4 for a thread between
two pages. That is why nobody is ever between two pages without a latch.

## What it costs

- A high key on every page, about the size of a node pointer key.
- Two mini-transactions for a split instead of one, and a second way down for
  step 2. The way down could begin at the father the search came through,
  because pages don't disappear.
- An insert that meets a split under way may wait for the father, only to find that the
  work is done.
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
3. **Is it enough that inserts that go right finish old splits?** A list of the splits
   under way in memory, per index, would tell them from those left behind. Then every
   writer could help that sees a flag.
