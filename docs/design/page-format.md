# One page format for key prefixes and the B-link split

Status: **implemented, see [the steps](#the-steps).** This is step 3 of
[#304](https://github.com/inno-rs/inno-rs/issues/304) and step 5 of
[#308](https://github.com/inno-rs/inno-rs/issues/308). It builds on
[key-prefixes.md](key-prefixes.md), which has the measurements, and on
[blink-split.md](blink-split.md), which has the new split.

Both features need new bytes in an index page, so they share one new format, called
the **prefix format** here. Its pages have a *shared prefix*, 4 bytes of the key in
each slot of the directory, a *high key* and an `UNFINISHED` flag. An index gets it
only if it is asked for when the index is created. Today's format stays the default
until the benchmarks of [#341](https://github.com/inno-rs/inno-rs/issues/341)
are done, and stays readable after that.

A later format, the **truncated format**, builds on this one. Its pages store both limits, and
their records leave out what the limits have in common. It has its own bit in the index and
the file format number 3. [prefix-compression.md](prefix-compression.md) describes it.

Line numbers are those of commit `3ac3184`. What was not checked is listed [at the
end](#what-was-not-checked).

## The decisions

| Question | Decision |
|---|---|
| Where do the prefixes go? | In the directory. A slot has 6 bytes: 4 of the key, then the pointer |
| Per slot or per record? | Per slot, on all pages. The search ignores them on pages with few slots |
| What does a page share? | The longest common prefix of its records, up to 32 bytes. It isn't derived from the limits |
| High key? | Yes, stored like a node pointer without its child page number, behind the directory |
| Lower limit? | No. Only the [truncated format](prefix-compression.md#the-limits) has one |
| `UNFINISHED`? | One bit in a fixed area of 40 bytes at the end of the page |
| How does a page say that it has the format? | Bit 14 of `PAGE_N_HEAP`, next to the bit for `COMPACT` |
| How does an index say it? | A new bit, 32, in `SYS_INDEXES.TYPE` |
| How do old versions refuse it? | By that bit, and by a new file format number in the system tablespace |
| New redo records? | Two: create a page, and set the high key and the flags |
| Long keys? | A limit of 3,072 bytes for a node pointer. Separators are cut short |
| Merges? | Only between children of the same father, so a merge doesn't change the limits of the father |

## The bytes

The header, the records and the heap don't change. Everything new is at the end of the
page, where the directory grows down from:

```
 16384  end of the page
 16376  FIL trailer (8 bytes, as today)
 16336  the tail (40 bytes, fixed)
 16336 - K        the high key (K bytes, K = 0 if there is none)
 16336 - K - 6    slot 0 (infimum)
 16336 - K - 12   slot 1
 ...              slot n is at 16336 - K - 6 (n + 1)
        free space
        the heap, growing up
```

**The tail**

| Offset | Bytes | Content |
|---:|---:|---|
| 16336 | 32 | the shared prefix, followed by zeros |
| 16368 | 1 | its length `S`, 0 to 32 |
| 16369 | 1 | flags: bit 0 is `UNFINISHED`, the others are 0 |
| 16370 | 2 | `K`, the length of the high key, or 0 |
| 16372 | 2 | where the key begins in the high key (the size of the record header) |
| 16374 | 2 | 0, reserved |

Numbers are big-endian, as everywhere in the page. The tail and the trailer fill 48 of
the last 64 bytes of the page. So a search finds everything that isn't a slot in one
cache line, if `K` is short. The directory isn't aligned, because `K` varies. A slot
can lie across two cache lines, which `u32::from_be_bytes` doesn't mind.

**A slot** has the 4 bytes of the key that follow the shared prefix, big-endian, and
then the 2-byte pointer. If the key ends sooner, zeros follow. The key is the first
`n_unique_in_tree` fields of the record. What comes after it must not be used, because
`DB_TRX_ID` is next in a clustered index and changes in place. The prefixes of the
infimum and the supremum slot are 0 and are never read.

**The high key** has the bytes that the node pointer to the right neighbour has,
without its last field, the child page number. That is the NULL bits and the lengths,
the 5-byte header, and the key. In the header, `n_owned`, the heap number and `next`
are 0. The page number is left out because it is the page's `next`: two copies could
differ, and today's split to the left and the merges change `next` without changing
the limit. To finish a split, a writer appends `next` and has the node pointer.

The header is worth its 5 bytes. With it, the high key can be compared by the code
that compares records, and `rec_key_len` (`src/rem/rem0cmp.rs:607`) finds where its
fields end. A search key with few fields needs that.

The high key isn't a record. It has no heap number, and neither the record list nor
the directory nor the free list leads to it. So locks, purge and scans can't meet it.

### The shared prefix

`S` is the length of the longest common prefix of all user records, at most 32:

- An insert into an empty page takes the whole key, up to 32 bytes.
- An insert of a key that doesn't begin with the shared prefix cuts it to what is
  common, and computes all slots again. That needs no space, and it can happen at most
  32 times before the page is rebuilt.
- A delete changes nothing. So the prefix can be shorter than it could be.
- Building a page anew (create and copy, reorganise) finds the longest one again.

The result doesn't depend on the order of the inserts. This matters for redo, see
[below](#redo).

The leftmost node pointer of a level (`REC_INFO_MIN_REC_FLAG`) counts as well, with
the key that is stored in it, although a search ignores that key. This costs nothing
and saves a special case. No slot ever points to that record: the slots between the
first and the last own at least 4 records and point to the last of them, and the last
slot points to the supremum.

**Why not derive it from the limits?** Both issues suggest it: all keys between the
lower limit and the high key share what those two share, and it would never change
between a split and a merge. But the root and the pages at both ends of a level have
no limits, or only one. The root would have no prefix at all, and for a `BIGINT` key
its slots would be useless, as the first 4 bytes are equal. Limits also share less
than the records do. And a page would have to store the lower one.

### Is the lower limit stored?

No. This answers question 1 of blink-split.md.

- The split doesn't need it, and neither does the prefix.
- A backward scan needs the lower limit of the page it is on. The search that led it
  there has just seen it: it is the key of the last node pointer it followed, or the
  high key of the last page it left to the right.
- `btr_validate_index` goes through a level from left to right, so it knows the limit
  from the page before.

It would cost as much as the high key, on every page.

### Prefixes per slot, on all pages

The measurements in key-prefixes.md don't give one winner:

| Layout | Small leaves | Large pages | Costs |
|---|---|---|---|
| Per slot, always used | up to 34 % slower | 15 to 35 % faster | 4 bytes per slot |
| Per record | 30 to 40 % faster | about the same | a quarter fewer records in inner pages; every insert moves half of the array |
| Per record on leaves, per slot above | best estimate for a read | | two directory layouts in one format |

Per slot is chosen because it is the only one that keeps the directory as it is: the
same slots, the same `n_owned`, and the same moments at which they split and merge.
Only the size of a slot changes. The loss on small leaves comes from *using* the
prefixes, not from having them. So **a search uses them only if the page has at least
8 slots**, and otherwise does what it does today. The number is a constant in the code
and not part of the format, so #341 can change it.

Rejected:

- **An array of its own beside the pointers,** as #304 proposes, for the sake of SIMD.
  AVX2 can take the prefixes out of the 6-byte slots with a shuffle, so it doesn't need
  this. Two arrays also mean that one of them has to move whenever the other one grows.
- **No prefixes on small pages.** The format would change back and forth while a page
  fills, each time with a move of the whole directory and a rule for redo.
- **Mixed leaves and inner pages.** That is the best estimate, 2.4 instead of 1.2 % of
  a read, and twice the code. If #341 shows that small leaves matter, it can be a
  second format with another bit.

### Rejected places for the high key

- **As the first record of the heap,** as PostgreSQL does. It would get a heap number
  and could be locked. `page_copy_rec_list_end` also recognises a new page by its two
  heap records.
- **Between the header and the heap.** The heap would have to move when the length
  changes.
- **A fixed area.** Keys have no fixed length.

At the end of the page, a change of `K` moves the directory, which has 24 bytes on a
leaf of YCSB and about 1.1 KB on a full inner page. This happens once or twice in a
split or a merge, which copy much more.

### What it costs

`C` is the room for records in an empty page: 16,204 bytes instead of 16,252. The high
key goes off that. The directory reserves `6 n / 4` instead of `2 n / 4` bytes for `n`
records.

| Page | Tail | Prefixes | High key | Together |
|---|---:|---:|---:|---:|
| Leaf, 15 records, `BIGINT` | 40 | 16 | 13 | 69 bytes, 0.4 % |
| Inner page, 755 records in 189 slots, `BIGINT` | 40 | 756 | 13 | 809 bytes, 4.9 % |
| Leaf, 150 records, text key of 16 bytes | 40 | about 110 | 24 | about 174 bytes, 1.1 % |

A full inner page with a `BIGINT` key has room for 875 records instead of 928, 6 %
fewer. The high key gets one more byte for every 8 columns that can be NULL, as node
pointers do today.

### Long keys

Every page must be able to take the high key that a split or a merge gives it. Let `h`
be the longest high key and `m` the longest record. A page that has overflowed can
always be split if

```
2 m + h <= C
```

To see it, let the left page take as many records as fit beside a new high key: more
than `C - h - r` bytes, where `r` is the first one that doesn't fit. The page had at
most `C - k` bytes of records before the new one came, where `k` is its old high key,
and the new one has at most `m`. The right page inherits `k`, so its records fit if
the left page took at least `m`. With `r <= m` this follows from the line above.

So the format has two limits:

- **A node pointer has at most 3,072 bytes**, including its header. A longer key gives
  `DB_TOO_BIG_RECORD`, where today the limit is half a page. Inner pages then always
  have room for 4 records and the high key. The definition of a secondary index is
  checked when the index is created, by the longest values that its columns allow. The
  encoding can make a value longer, and the columns of a clustered index aren't checked
  at all, as in 1.0.6. So every key is also checked when it is inserted.
- **A leaf record has at most 6,500 bytes.** Longer ones store columns externally,
  which happens above about 8,100 bytes today. `2 * 6500 + 3072 = 16,072` leaves 132
  bytes for slots and rounding. Columns of fixed length can't be stored externally. A
  table whose rows are longer than 6,500 bytes because of them is refused with
  `DB_TOO_BIG_RECORD`, also if today's format takes it.

**Separators are cut short.** When a leaf is split, the node pointer and the high key get
a key that is above the last one on the left and not above the first one on the right,
but as short as it can be (`shorten_separator`, `src/rem/rem0key.rs`):

- The fields before the first one that differs stay as they are.
- The field that differs is cut after the first character that differs, and gets its
  terminator again. If that is above the key on the right, one more character stays. This
  happens in a text whose next character sorts before a space.
- Each field after it gets the shortest value of its column: NULL, an empty string, or the
  number 0 in an ASCII number. If nothing before it has become smaller, only a value that
  isn't above that of the right key will do.

Between `smith, john` and `smythe, anna`, this gives `smy` and an empty string. A field of
fixed length stays whole. The result is a key of the index like any other: it has all its
fields, no whole key begins with it, and it fits into a `COMPACT` record. So neither the
page, nor redo, nor the search has to know about it, and the format is the same.

Two rules make this possible. Nothing may assume that the high key is equal to the first
key on the right, only that it is above all keys on the left and not above any on the
right. And nobody may read column values from it.

**Only the split of a leaf cuts.** The split of an inner page takes the key of one of its
node pointers as it is, because that also separates the leaves below.

An index in this format doesn't always have the encodings of its fields at hand. Redo and
the insert buffer make up their index from bytes, but they never split a page.

## The format flags

**On the page,** bit 14 (`0x4000`) of `PAGE_N_HEAP` is set. Bit 15 marks `COMPACT`
already, and a page has room for only about 2,000 records, so the bit is free. Most
page functions have only the page. Redo has only the page and the description of a
record, and a merge from the insert buffer has a made-up index
(`IbufRec::build_entry`, `src/ibuf/ibuf0rec.rs:364`), which doesn't even know that its
keys are normalised. **So page functions always take the format from the page.** The
index says only what `page_create` should make.

A new `FIL_PAGE_TYPE` was the alternative. But `INDEX` is compared in many places, and
the merge from the insert buffer *throws away* the entries for a page that isn't an
`INDEX` leaf (`src/ibuf/ibuf0merge.rs:150`).

**On the index,** bit 32 of `SYS_INDEXES.TYPE`, `DICT_PREFIX_PAGES`. It is valid only
together with `DICT_NORMALIZED`, in a `COMPACT` or `DYNAMIC` table.
`src/dict/dict0load.rs:296` refuses unknown bits with `Unsupported`, and 1.0.6 does so
with `DB_UNSUPPORTED`. So neither can open the table.

**On the database.** The refusal of the table isn't enough. Merges from the insert
buffer and redo work on pages without asking the dictionary. An old engine would read
`PAGE_N_HEAP` as 16,384 more records and 2-byte slots, and write into the page. There
is a mechanism for this: the system tablespace has a file format number, and both
engines refuse to start if it is above 1 (`src/srv/srv0engine.rs:719-751`, and the
test `newer_file_format_is_refused`). Creating the first index in the new format sets
it to 2, and makes a checkpoint **before** the first page is created, so that the
number is in the file and not only in the log. Without a redo log
(`INNODB_REDO_LOG=0`) there is no checkpoint, and the pages are only flushed and
synced. The number stays if the creation fails later or the index is dropped. The
number of a table's format, in its flags, stays 0 or 1.

**While the format was in work, the number was 25 and not 2.** Such databases have pages
without high keys, and only unit tests could create them. The finished engine doesn't
know 25 and refuses them, as 1.0.6 does.

The dictionary checks both ways: an index with the bit can't be created or loaded as
long as the number is lower. That would be `DB_CORRUPTION`, because older versions
wouldn't refuse the database.

There is one gap, and it can't be closed for versions that exist already:

- **1.0.6 checks the number before recovery** (`srv/srv0start.c:1633`), so it refuses
  in all cases.
- **This engine checked it after recovery**, up to step 1 of [the plan](#the-steps).
  After a *crash*, such an older build replays records on pages in the new format,
  stops with a warning at the first record type that it doesn't know, and only then
  refuses. By then it may have damaged pages. After a clean shutdown there is nothing
  to replay, and it refuses cleanly.
- **The refusal of 1.0.6 isn't harmless.** Its shutdown after the check overwrites a
  checkpoint and the first block of the log. Committed rows can be lost, even after a clean
  shutdown. [`ON_DISK.md`](../compat/ON_DISK.md#the-prefix-format-not-in-106) describes it.

The check is now before recovery (step 1, done). If the page with the number is torn,
it also looks at the copy in the doublewrite buffer. A number that is only in the log
is refused after recovery, which is harmless: because of the checkpoint, there are no
pages in the new format yet. The release with this check should come before the one
that can create the format. There is no way back to an older version: the number
stays when the last of these indexes is dropped.

**Who keeps today's format**

| | Why nothing happens to it |
|---|---|
| Typed indexes, those of 1.0.6 included | don't have the bit, as it needs `DICT_NORMALIZED` |
| `REDUNDANT` tables | the same. Redo has no description of their fields, so it couldn't find the end of the key |
| Compressed pages | the setting is ignored for these tables. The compressed page has a directory of its own |
| The insert buffer tree, and the dictionary's tables | are created without the setting. The dictionary's tables are `REDUNDANT`, too |
| Normalised indexes that exist already | the format is fixed when an index is created |

The setting is `page_format`, `plain` (the default) or `prefix`, and `truncated` for the
later format, which the same indexes can have. It is a variable of
`Config` and `ib_cfg_set`, and a field of `SrvConfig`. It can't be changed after the
startup. `INNODB_PAGE_FORMAT` in the environment overrides it, so that tests and
benchmarks can run every program with all formats. `ib_cfg_get_all` doesn't list it,
because it returns the 36 names of 1.0.6. An index whose type has the bit where the
table above doesn't allow it is refused with `Unsupported`, when it is created and when
it is loaded.

## What changes in the code

The slot size, and with it the start of the directory, now depends on the page.
`page_dir_get_nth_slot(n)` becomes `page_dir_get_nth_slot(p, n)`, and
`page_dir_calc_reserved_space` and `page_get_free_space_of_empty` take the page as
well. A function that writes a pointer into a slot of a new page also writes the
prefix, so it needs the index for the length of the key.

**`src/page/page0page.rs`**

| Line | Function | Change |
|---:|---|---|
| 315-339 | `page_is_comp`, `page_dir_get_n_heap`, `page_dir_set_n_heap(_zip)` | mask `0x3FFF`, keep both bits. Nobody else reads the raw field |
| 622-635 | `page_dir_get_nth_slot`, `..._slot_get_rec`, `..._slot_set_rec` | by the format of the page; `set_rec` writes the prefix |
| 593 | `check_rec` | the upper limit may stay |
| 664 | `page_dir_calc_reserved_space` | 6 bytes per slot |
| 722 | `page_dir_delete_slot` | move whole slots; clear 6 bytes |
| 748 | `page_dir_add_slot` | the same move, with the size of the slot |
| 766, 792 | `page_dir_split_slot`, `page_dir_balance_slot` | nothing but the index argument |
| 833-869 | the functions for free space | the tail and `K` count as used |
| 874 | `page_rec_needs_ext` | nothing, it isn't called. The limit of 6,500 bytes is in `rec_needs_ext` (`src/btr/btr0blob.rs`) |
| 957, 977 | `page_create_logged`, `page_create` | the format; clear the tail; redo type 52 |
| 1339, 1400 | copying the end or the start of a list | nothing: inserts, or the function for new pages |
| 1511 | `page_delete_rec_list_end` | the pointer to the supremum moves down with prefix 0 |
| 1654 | `page_delete_rec_list_start` | nothing: single deletes |
| 1795, 1902 | `page_simple_validate`, `page_validate` | see below |
| new | `page_set_high_key` | writes high key and flags, and moves the directory |

`page_set_high_key` changes nothing and says so if the key doesn't fit above the heap.
The space that is reserved for the directory counts as used there. Otherwise the page
could get so full that it can't be reorganised, because that inserts its records one by
one and keeps the reserve.

**`src/page/page0cur.rs`**

| Line | Function | Change |
|---:|---|---|
| 159 | `search_typed` | reads pointers by the page's format, no more. Merges from the insert buffer come here |
| 224 | `search_normalized` | [the new search](#searching). The limit for `n_slots` at 263 |
| 405 | `page_cur_insert_rec_low` | before it links the record: cut the shared prefix if necessary |
| 607 | `page_cur_insert_rec_zip` | nothing, compressed only |
| 859 | `page_copy_rec_list_end_to_created_page_logged` | find `S` first, then write the slots |
| 981 | `page_cur_delete_rec` | if the slot pointed to the record, it gets the prefix of the one before |

Delete marks, updates in place, purge's reads and `btr_set_min_rec_mark` don't change
a key, a slot or the tail. Purge deletes with `page_cur_delete_rec`.

**`src/btr/btr0btr.rs`**

| Line | Function | Change |
|---:|---|---|
| 429, 774 | `btr_page_create_low`, `btr_page_empty` | create in the format of the index |
| 713 | `btr_page_reorganize_low` | in `log0apply.rs:458`: keep the format, the high key and the flags |
| 871 | `btr_root_raise_and_insert` | the new page has no high key, nor has the root |
| 1015, 1081 | `btr_page_get_sure_split_rec`, `btr_page_insert_fits` | nothing. The new `btr_page_fit_split_rec` takes the split point that they and the heuristics chose, and moves it to the nearest one at which both halves have room. The new high key of the left page counts, and the old one on the right |
| 1275 | `btr_page_split_and_insert` | sets both high keys. In a split to the left, the *new* page gets the new one, and the old page keeps its own |
| 1725 | `btr_lift_page_up` | the page that takes the records has no high key |
| 1803, 2028 | `btr_compress`, `btr_discard_page` | [the rules for merges](#merges) |
| 2187, 2328 | `btr_validate_level`, `check_father` | see below |

**Elsewhere**

| Place | Change |
|---|---|
| `src/btr/btr0cur.rs:1009` | an insert can use `PAGE_DIR_SLOT_SIZE` bytes for a slot: 6 |
| `src/btr/btr0blob.rs:350`, `src/btr/btr0cur.rs:916,1065,1958` | which records store columns externally: `rec_needs_ext` with the limit of 6,500 bytes |
| `src/btr/btr0cur.rs:1746` | half of an empty page becomes the new limit |
| `src/btr/btr0cur.rs:1418` | `pessimistic_delete_low` replaces a father's pointer; see [merges](#merges) |
| `src/row/row0ins.rs:441` | `check_key_size`: 3,072 bytes |
| `src/dict/dict0mem.rs:1152` | `index_too_big_for_tree`: the same two limits |
| `src/ibuf/ibuf0rec.rs:404`, `ibuf0ibuf.rs:519,658`, `ibuf0merge.rs:208` | see [the insert buffer](#the-insert-buffer) |
| `src/page/page0zip*.rs` | nothing. Its uses of the directory are for pages without the bit |
| Checksums and the doublewrite buffer | nothing. They treat a page as bytes |

**Validation.** `page_validate` checks in addition that every key begins with the
shared prefix; that every slot has the right prefix; that `S`, `K` and the header size
are possible, and unused bytes are 0; that the heap ends below the directory; and that
all keys are below the high key. The prefix doesn't have to be the longest possible.
`btr_validate_level` checks that only the last page of a level has no high key, that
the keys on the next page aren't below it, and that the node pointer to the next page
has the same key.

## Redo

| Change | Record | Enough? |
|---|---|---|
| Insert | `MLOG_COMP_REC_INSERT` | yes |
| Delete, delete a list | `MLOG_COMP_REC_DELETE`, `MLOG_COMP_LIST_*_DELETE` | yes |
| Copy to a new page | `MLOG_COMP_LIST_END_COPY_CREATED` | yes |
| Reorganise | `MLOG_COMP_PAGE_REORGANIZE` | yes. Tail and high key come from the page itself |
| Delete mark, update in place, min-rec flag | as today | yes. They don't touch the new bytes |
| Create a page | **new: `MLOG_PAGE_CREATE_PREFIX`, 52** | has no body, like `MLOG_COMP_PAGE_CREATE` |
| High key and flags | **new: `MLOG_PAGE_SET_HIGH_KEY`, 53** | flags (1 byte), header size (2), length (2), the bytes |
| Clear `UNFINISHED` | `MLOG_1BYTE` | yes |
| `next`, `prev`, level, index id | as today | yes |

**Why the bytes are the same.** Replay calls the same functions on the same page. What
they need is on the page or in the record: the format is a bit of the page, and the
end of the key follows from the index description, which has the length of every field
and the number of key fields. `mlog_parse_index` (`src/log/log0apply.rs:140`) also
recognises the restore field, so `n_unique_in_tree` is right there. It doesn't know
that the keys are normalised. So nothing that writes a page may ask for that.

One case doesn't run the same function: a copy to a new page writes its slots at the
end, and replay makes single inserts. The pointers are equal today, because the
function imitates the inserts. The prefixes are equal because `S` doesn't depend on
the order, and each slot follows from `S` and its record.

Debug builds already prove this for every mini-transaction. They replay its records on
the old page and compare **all** bytes (`src/mtr/mtr0mtr.rs:560-640`). For free space
this means that whoever shortens the high key or removes a slot must leave the same
bytes behind in both cases. Using one function for both does that.

**A crash between two mini-transactions** replays whole ones only. Then the page has
either all of a change or none of it, so prefixes, slots and records always belong
together. What can be missing is a node pointer, and `UNFINISHED` says so, as in
blink-split.md. With today's split nothing can be missing, because it is one
mini-transaction.

The records stay inside this engine: `MLOG_BIGGEST_TYPE` (`src/mtr/mtr0types.rs:76`)
goes from 51 to 53, and `log0recv.rs` needs to write and parse them.

## Searching

`k` is the search key, as in `TupleKey`. It may have fewer fields than the records,
and its last field may be cut off.

**In a page** with fewer than 8 slots, for a search key with the min-rec flag, or if
`k` is shorter than the shared prefix but equal as far as it goes: today's search.

Otherwise:

1. Compare `k` with the shared prefix. If they differ, all records are on one side. If
   `k` is smaller, go on in the first slot with records, else in the last. The matched
   bytes are where they differ.
2. Take the 4 bytes of `k` after the shared prefix, twice: `lo` is filled up with
   `00`, and `hi` with `FF`.
3. Count the slots with a prefix `x < lo`, whose records are below `k`, and those with
   `x > hi`, whose records are above `k`. No pointer is followed for this. The prefixes
   are in order, so the count halves the slots. The constant `COUNT` switches to the other
   way, which looks at all slots: 8 at a time with AVX2 if the CPU has it, which is
   detected at run time, otherwise in a plain loop.
4. Halve the slots that are left as today, following their pointers and comparing the
   whole key. Then walk through the last slot, as today.

**Why it is right.** Keys are self-delimiting: no whole key is the beginning of
another one. If `x < lo`, they differ first at a byte where `lo` isn't 0, so it is a
real byte of `k`. And the record hasn't ended there, or its whole key would be the
beginning of `k`. For `x > hi` it is the same with `FF`. So the order is that of the
first different byte, for all four modes. Everything else is compared in full. In
particular an **equal prefix never decides anything**.

**Short search keys** stand for all records that begin with them, and the mode says on
which side those are. #304 fills them up with zeros only, which puts `k` below them in
every mode. With both bounds they lie between `lo` and `hi`, and are compared.

**`MatchCache`.** A slot that is decided by its prefix has matched `S` bytes and those
before the first difference in `x ^ lo` or `x ^ hi`. That is exact, so the result is
the same as today's, and the duplicate checks and foreign keys
(`src/row/row0ins.rs:181,354,1303`) and the merge from the insert buffer
(`src/ibuf/ibuf0merge.rs:485`), which rely on it, don't notice. If one of the limits
is the infimum or the supremum, the caller's value stays, as today.

**The min-rec flag.** That record is only met while walking, where today's rule holds.
Step 1 may start in the first slot because of a key that is ignored there; the walk
begins at the infimum, so it still finds the record.

**Infimum and supremum** are only ends of the loop. Their prefixes are never read.

**Moving right.** After the search in a page, on every level:

- If the upper limit isn't the supremum, the key is below a record of this page, so it
  is below the high key. **Nothing has to be compared.** This is nearly always the
  case.
- Otherwise, and if there is a high key, compare `k` with it by the same rules as with
  a record. If the high key counts as *below* `k` in this mode, latch `next` and
  search there.

These are the rules of blink-split.md: `LE` and `G` go right on an equal key, and `L`
and `GE` don't. Using the same comparison also covers short keys, and a search key
with the min-rec flag never goes right. After a move, the lower match is that with the
high key, which is what the missing node pointer would have given. If the search stays
because the key is below the high key, that gives the upper match for the same reason: the
first row of the next page can be a duplicate in a unique index, and nothing else tells an
insert to look there.

The high key is on the page, so it is read from a cache line that the search has open
anyway if it is short.

### A small experiment

key-prefixes.md measured other layouts, so the search above was added to a copy of
that benchmark. The test there found the same record and the same matched fields and
bytes as the engine's search in all modes, with short keys and with cut-off ones.

The times are too noisy to decide anything: other programs used the machine, and there
were only 3 rounds. For `BIGINT` keys and three columns outside the cache, leaves of
150 and 400 records were 13 to 24 % faster than today (medians), in the range of the
separate arrays. Inner pages with three columns were 15 % slower, also as before.
Whether 8 slots is a good limit couldn't be seen. The code was not kept.

## Effects on the rest

### Merges

The first version of blink-split.md let a merge move the first pointer out of a father.
The father then began at a later key, and its left neighbour had to get a new high key,
and so on upwards. This design avoids that with one rule:

> **A father never loses its first node pointer, except together with the whole page.** The
> first node pointer always has the key where the page begins (or the min-rec flag, at the
> left end of a level). Apart from splits, a page's limits only change when it takes over
> the range of a neighbour that is removed.

These rules are modelled in `spec/`. Five corrections came out of that, which are listed
[below](#what-was-corrected). A merge holds the index latch exclusively
and changes everything in one mini-transaction.

**Who is a sibling.** The father of a page is the page above it in whose range it lies,
whether its node pointer is there or still missing. Siblings are neighbours with the
same father. This has to be decided by the limits and not by the node pointers:

- The page to the right is `next`. It is a sibling unless the high key of the page is
  equal to that of the father (or both have none).
- The page to the left is a sibling unless the page begins where its father begins, which
  means that its node pointer is the first one of the father. It is found by following
  `next` from the child of the node pointer before, until a page has `next == page`.
- A page is an only child if it has a sibling on neither side.

**What happens on a merge.** *The code does it differently:* `src/btr/btr0merge.rs` follows
[merging and shifting](blink-split.md#merging-and-shifting), already with the exclusive
index latch. It always merges to the left, an empty leaf is merged like any other, and an
only child gets a neighbour first. `btr_compress` and `btr_discard_page` stay as they are, for
the other formats. The three points below are the older design.

- **`btr_compress`** merges only siblings. The page that stays has the rows of both, and
  the high key, the `UNFINISHED` flag and the `next` of the right one. These count when
  it checks whether everything fits. The node pointer of the right one is removed. If the
  right page is the one that stays, the pointer of the left one leads to it, and the page
  before the two gets it as its `next`. That page exists whenever the pair isn't at the
  left end of the level. The function merges to the right only at the left end today, so
  it has no code for this.
- **An empty page** (`btr_discard_page`) goes in the same way. If it has a left sibling,
  that one takes over the high key, the flag and `next`, and the pointer of the empty page
  is removed. If it is a first child, its pointer leads to the right sibling from now on,
  the pointer of the right sibling is removed, and the page before the empty one, which
  has another father, gets the right sibling as its `next`.
- **An only child** isn't merged. If it gets empty, it is removed together with all pages
  above it that are only children too, as described in the next section. Leaving such pages
  empty isn't good enough: a queue that deletes its oldest rows would leave two pages for
  every 750 behind, and every search for the first row would read them all.

`pessimistic_delete_low` then never has to replace a father's pointer in this format,
because the first pointer of a page is deleted only together with the page.

The price is that a last child and the first one of the next father aren't merged.
That is one pair in several hundred.

**Unfinished splits.** A merge can meet pages without a node pointer, on every level, and
doesn't have to finish their splits first. It always takes the neighbour from `next`, never
from the father, and it changes only the node pointers that are there:

- If the pointer of the right page is missing, there is none to remove. The merge undoes
  the split. The flag of the left page was about the page that is gone, so the flag of the
  right one replaces it.
- If the pointer of the left page is missing, it stays missing when the right page takes
  its place. The flag for it is on the page before, where it has been all the time.
- The next pointer in the father can lead further right than `next`. Whoever merges with
  that page loses the one in between, with all its rows.

A flag that a leaf takes over also means that its free bits must go to 0, see
[the insert buffer](#the-insert-buffer).

### Removing an only child

*There is a simpler way,* found later: [merging and shifting](blink-split.md#merging-and-shifting)
in several small steps, which works with and without the exclusive index latch. It needs a
tree that can have empty leaves. That is what was built, so nothing in this section is
needed any more.

The empty leaf is `C[0]`. Above it are `C[1]` to `C[k-1]`, each with only the one below
as its child, and `F` is the first page above them that has another child. All pages `C`
have the same limits, `low` and `high`. That range goes to one side **on all levels**:
to the left if `C[k-1]` has a left sibling, otherwise to the right. `L[i]` and `R[i]` are
the pages left and right of `C[i]`. Only `L[k-1]` or `R[k-1]` has the father `F`. The
others have other fathers, and that is why this isn't a series of merges.

**It is a single mini-transaction.** If the leaf alone goes first, its father still has a
pointer to a freed page. The model finds a search that latches it. A crash in between
would leave the tree like that, and no flag says so.

1. Hold the index latch exclusively and no page. A thread that has the leaf latched
   already must let go of it first, see step 4. Reserve the extents, as today.
2. **Go down once** from the root with the key of the last row, to the right where the high
   key says so. Remember on each level the page, its `low`, and whether its node pointer is
   there. It is there if the last move to the page went down and not to the right. `low` is
   the key of that pointer, or the high key of the page before. The index latch keeps all
   of this right until the end.
3. **Find `F`.** Begin with the leaf. As long as the page has the same `low` and the same
   high key as the page above, that one goes too. Don't count the node pointers of the page
   above: if there is one, another child can still be without a pointer. If this arrives at
   the root, the whole tree is empty. Then free all `C`, make the root an empty leaf
   without a high key, and stop.
4. **Find the neighbours and latch the pages.** `L[k-1]` is found from the pointer in `F`
   with the last key below `low`, or if there is none, by a search for the last page of that
   level that begins below `low`. `L[i-1]` is found from the last pointer of `L[i]`. In both cases,
   follow `next` until it leads to the `C` of that level. There is no `L[i]` if `low` is the left end of the
   level. `R[i]` is `C[i].next`. Latch exclusively `F`, and on each level `L[i]`, `C[i]`,
   `R[i]`. The order of the levels doesn't matter, because nobody else holds an inner page
   while the index latch is held exclusively (see `Descent` in `src/btr/btr0cur.rs`). **The leaves must be latched from left to right**, because
   forward scans hold one leaf and wait for the next. A search for `L[0]` that begins when
   `C[0]` is latched already can deadlock.
5. **Check the space** on all pages before the first change. To the left, each `L[i]` needs
   room for `high`. To the right, each `R[i]` with `i > 0` needs room for `low` in its first
   node pointer. If a page has no room even after reorganising it, do step 1 of a split on
   that page, without a row, so that one of the halves has room: the new page if the range
   goes to the left, the old one if it goes to the right. Then begin again at step 2,
   because the neighbours are others now. This split can be a mini-transaction of its own
   or part of the same one. Its step 2 comes at the end, or from the next writer.
   Before step 7 of [the steps](#the-steps), searches don't move right yet. Until then it
   has to be a complete split of today, with the node pointer.
6. **To the left**, on each level `i` from 0 to `k-1`:
   - `L[i]` gets the high key, the flag and the `next` of `C[i]`.
   - If `R[i]` exists, `R[i].prev = L[i]`.

   Then remove the pointer to `C[k-1]` from `F`, if it is there.
7. **To the right**, on each level `i` from 0 to `k-1`:
   - If `L[i]` exists, `L[i].next = R[i]`. Its high key and its flag stay.
   - `R[i].prev = L[i]`, or `FIL_NULL` if there is no `L[i]`.
   - If `i > 0`, the first node pointer of `R[i]` gets the key `low`, or the min-rec flag if
     there is no `L[i]`. Its child stays.

   Then remove the pointer to `R[k-1]` from `F`, if it is there. The pointer to `C[k-1]`
   keeps its key, and the min-rec flag if it has it, and leads to `R[k-1]` from now on.
8. For the leaf level: move the row locks of `C[0]` to the supremum of `L[0]`, or to the
   first row of `R[0]`. Lower the free bits of `L[0]` if its high key got longer, and set
   them to 0 if it now has the flag. Increment the modify clocks.
9. Free all `C`, end the mini-transaction, and then see if `F` is worth merging.

With `k = 1` this is the removal of an empty page that has a sibling, so one function can
do both. Steps 1, 2 and 4 are needed for `btr_compress`, too.

If there is no space for a split in step 5, an empty leaf may stay where it is. The model
allows that everywhere, and the tree still gives right answers. The rest of the engine had
three places that didn't cope with an empty leaf, and does now: the search for its father,
a cursor that stores its position there, and the merge from the insert buffer, which threw
the entries away.

### What was corrected

The first version of this section was right about who merges with whom. It was wrong or
silent in these places. The first one was noticed while the model was written, and the
model can't show it, because it has no bytes. For the others, the model has a run that
fails without the rule, or that passes without the old one:

1. It said that the limits of a page don't change as long as it keeps a node pointer. The
   pages beside a removed range do change them, on every level. So **the space problem that
   this design wanted to avoid comes back** when an only child is removed: up to `k` pages
   need room for a longer key, and not only one sibling. Step 5 is new.
2. It didn't say that the page before gets a new `next` if a first child is merged to the
   right or removed. That page has another father. Without it, a forward scan goes on to a
   freed page.
3. "No other child" can't be decided by the number of node pointers. After a crash the
   other child may lack its pointer. Whoever counts pointers loses that child's rows.
4. It didn't say what a merge does with unfinished splits, and blink-split.md wanted them
   finished first. That isn't necessary.
5. It didn't say that a removal has to be one mini-transaction.

### Optimistic readers

There are none in the tree today. `supports_optimistic_reads` is used only in the
virtual memory pool (`src/buf/pool/vm_ops.rs`), and buffer-pool.md leaves them for
later. The format suits them: a search reads the tail, slots and records, and writes
nothing. They would read pages in the middle of a change, so `S`, `K`, `n_slots` and
every pointer have to be checked against the page before they are used. Today's search
does this for the pointers, and the new one must for the rest: a damaged page gives
`DB_CORRUPTION` and not a panic.

### Saved positions

Nothing changes. Cutting the prefix and setting a high key move no record, so a saved
pointer stays right. Splits, merges and reorganising change the modify clock as today.

### The insert buffer

- A leaf with `UNFINISHED` must have free bits 0, as in blink-split.md, so all
  functions that set them (`src/ibuf/ibuf0bitmap.rs:206-365`) have to look at the
  flag.
- A leaf that **takes over the flag** in a merge or a removal gets free bits 0 in the
  same mini-transaction.
- A page that gets a **longer high key** has less room. Its free bits must go down in
  the same mini-transaction, or before. Today `btr_discard_page` doesn't touch the
  bits of the neighbour, because nothing changes there.
- An entry needs up to 6 bytes for a slot instead of 2. The volume of a buffered entry
  is computed without the page, so it must always count 6. The page then has a little
  less in it than it could.
- An insert into a secondary index can take the place of a deleted entry, and make it
  longer. The free bits have to go down then, too, in all formats. 1.0.6 forgets this.
- The merge searches with a made-up index, so it uses `search_typed`. That works, as
  long as the page functions take the format from the page.

### Backward scans, and who follows `prev`

**Confirmed:** a backward scan already goes back to the root for every page.
`move_backward_from_page` (`src/btr/btr0pcur.rs:440`) stores its position, commits,
and searches again. So giving up `prev` costs it no new descent, if the scan keeps the
lower limit that the descent has seen, and then searches for the last key below it
with `PAGE_CUR_L`. Without that limit, it would need two descents if the first rows of
a page are gone.

**Done for all formats:** the limit in `BtrCur::low`, and the forward scan without its
check. The key of a node pointer has all the fields that order a leaf, also in typed
indexes and those of 1.0.6. The only key that means nothing is the one with the min-rec
flag, and its page has no page before it. The limit is as good as the saved position:
both are right as long as the modify clock of the page is the same, so **a split that
raises the lower limit of a page has to increment its clock**, even if it moves no
record.

The limit can be a separator that was cut short, so it doesn't tell whether the first row
of the page is gone. In the older formats the scan compares the two, and ends on the
supremum of the page before if they differ, as 1.0.6 does. In the prefix format it ends on
the last record if there is one. So with READ COMMITTED it doesn't lock that gap.

A scan doesn't know the limit if it came to its page through `next`, or if it opened
the cursor to go forward, and then turns round. The older formats follow `prev` then.
In the new format the scan first searches for the row it stands before, with
`PAGE_CUR_L`. For an empty leaf that is its high key, and for an empty last leaf the
right end of the tree. After this search it knows the limit, and goes on as above. So
turning round can cost a second search, once. `move_to_next_page` could keep the high
key of the page before instead, but every forward scan would pay for that.

But scans aren't the only ones, as the issue suggests. These follow `prev` or check
it:

| Place | Instead |
|---|---|
| `btr0pcur.rs:425`, forward scan | drop the check (done) |
| `btr0pcur.rs:271,501` | only ask whether it is `FIL_NULL`, which stays right |
| `btr0pcur.rs:459`, `btr0cur.rs:333-349`, backward scan | the limit, as above (done; the older formats still follow `prev` when a scan turns round) |
| `btr0cur.rs:306-331`, `BTR_MODIFY_TREE` latches the left neighbour | find it through the tree: the child of the pointer before, or the last page below the pointer before in an ancestor. The index latch is exclusive, so it can't change (done) |
| `btr0cur.rs:1810`, `btr_cur_pess_upd_restore_supremum` | the same way through the tree (done) |
| `btr0btr.rs:1199,1606,1817,2038`, split, level list, merge, discard | the same way through the tree, `btr_page_before` (done) |
| `btr0btr.rs:2234,2287`, validation | the page before |
| `ibuf0ibuf.rs:1002`, volume of buffered entries | stays: that tree keeps today's split |
| `src/buf/pool/rea.rs`, read-ahead | stays: a wrong hint only costs a read |

The way through the tree needs a node pointer for every page. With the new split, one
can be missing, and then the page found is further to the left. Step 8 has to go right
from there until `next` is the page.

As long as today's split is used, `prev` is still exact in the new format too. It
stops being exact only with step 8, so these changes can be made one at a time.

### Allocating a page

`btr_page_alloc` used to latch the root for the segment headers. The format leaves
those where they are. The new split must read them from memory, see blink-split.md.

**Done for all formats:** the first search in a tree keeps the two inodes in
`IndexDef::segs`, and `btr_page_alloc` takes them from there. They are fixed from
`btr_create` until the tree is freed, so nothing resets them. TRUNCATE, DROP and a new
index all lead to a new `IndexDef`, and a copy of one starts without them. In debug
builds, `btr_page_alloc` compares them with the root if it is latched anyway. The insert
buffer still latches its root, because its free pages are in a list there.

## The steps

Each step can be merged alone and leaves main working. Until step 4, no index can be
created in the new format.

| | Step | Waits for | Test | A bug to plant |
|---|---|---|---|---|
| 1 | **Check the file format before recovery.** Done | – | Stamp a database with 3, add log records, kill it. The start is refused and no file has changed | Check after recovery, as today |
| 2 | **Pass the page** to the functions for slots and free space. No new behaviour | – | The existing tests, and the golden bytes of an empty page | – (nothing new) |
| 3 | **The page code:** the bit, the tail, slots of 6 bytes, the shared prefix, `page_set_high_key`, both redo records, `page_validate`. Used only by tests. Done | 2 | Random inserts, deletes, copies and reorganising; after each one `page_validate`, and replay gives the same bytes. The tests in `page0redo_tests.rs` run with the third format | Don't compute the slots again after cutting the prefix. Take bytes behind the key. Lose the high key when reorganising |
| 4 | **The flag:** `DICT_PREFIX_PAGES`, the setting, the file format number, the size limits, page creation in the tree. Today's split, no high keys written yet. Done | 1, 3 | The tree tests and the crash matrix with both formats. A build of main refuses the files. Keys and rows just below and above the limits | Create the number after the first page. Keep the old limit for keys |
| 5 | **High keys** with today's split, raise and lift, and the new rules for merges. The validator checks them | 4 | `random_ops_keep_tree_valid` with the new format and long keys; a queue that empties a tree of three levels from the left, the right and the middle | In a split to the left, give the new high key to the wrong page. Don't take over the high key in a merge. Don't lower the free bits. The mistakes with merges and removals in `spec/README.md` |
| 6 | **The search** with prefixes. Done | 3 | The result of today's search on random pages: all modes, key types, short and cut-off keys, min-rec flag, `MatchCache` | Fill up `hi` with zeros. Forget the `S` bytes in the match |
| 7 | **Do without `prev`, and move right.** The table above, high keys in the descent, the free bits look at the flag. The backward scans and the segment headers in memory are done | 5 | Trees made by hand with missing node pointers and wrong `prev`: all searches and scans give the right rows | `GE` goes right on an equal key. Follow `prev` in one place |
| 8 | **The new split** (step 6 of #308) for this format | 7, and the model with the new merge rules | Shuttle, and a crash between the two steps | Set the pointer before the link. Don't pass on `UNFINISHED` |
| 9 | **The book and `ON_DISK.md`** | 6, 8 | – | – |

Pages that were made in step 4 have no high keys, and step 5 would find them wrong. So
the setting existed only in test builds until steps 5 to 8 were done, and the number was
25. The format is final since the setting is public.

**What can be done at the same time**

- 1 and 2 at once: one is in `srv` and `log`, the other in `page`, `btr` and `ibuf`.
- While 3 is under way, the part of 4 in `dict`, `api` and `srv`, up to the point
  where a page is created. And the change to the model for step 8, in `spec/`.
- After 3, 6 (only `page0cur.rs`) beside 4 and 5 (`btr`, `dict`, `api`).
- Within 7, the segment headers (`btr_page_alloc`), backward scans (`btr0pcur.rs`),
  and the free bits (`ibuf`) are three separate pieces.
- 5, the rest of 7, and 8 change the same functions in `btr0btr.rs` and `btr0cur.rs`,
  so they go one after the other.

## Risks

- **Removing an only child** is the hardest new code, and rare. Random tests won't hit
  it by themselves, so it needs the tests of step 5 that aim at it, with small pages
  or long keys for three levels.
- **Prefixes that are wrong but look plausible** make a search miss rows without any
  error. `page_validate` finds them, and debug builds should call it after every
  change in tests.
- **A cut prefix never grows back by itself.** One outlier leaves the page without a
  useful prefix until it is split or reorganised. If this happens often, a delete of
  the outlier or a page that is read much could trigger a rebuild.
- **Ascending inserts** fill the left page of a split completely, and now it also
  needs room for a high key. Clustered leaves keep 1 KB free (`BTR_SPACE_RESERVE`). In
  other indexes one more record may have to move, and the page may have to be
  reorganised to close the gap.
- **Keys with few different values in front** get no faster and maybe slower: three
  columns on inner pages were about 10 % slower with slots.

**Only #341 can tell**

- whether whole reads get faster, with small rows and through secondary indexes,
- whether 8 slots is the right limit,
- what an insert costs with 6-byte slots, and how often prefixes are cut in real
  loads,
- whether 6 % fewer records in inner pages cost a level or cache misses that matter,
- if the format should be the default. The new split is faster with many threads, and is
  the default for this format.

## What contradicts the issues and the older documents

- **#304** wants the prefixes in an array of their own, for SIMD. They are in the
  slots.
- **#304** says that zeros at the end of a short key keep the order. They don't for
  search keys, as key-prefixes.md found.
- **#304 and #308** want the shared prefix from the limits. It comes from the records.
- **key-prefixes.md** says that AVX2 isn't worth its `unsafe`. The search now halves the
  slots instead. AVX2 and the plain loop are still there, until both ways are timed.
- **blink-split.md** calls the high key "the key of the pointer". Here it also has the
  header, so that short search keys can be compared.
- **blink-split.md** let merges change the limits of fathers, and has been corrected.
- **#308** speaks of backward scans when it gives up `prev`. The latching for tree
  changes, one lock function, the merges and the validation follow it too.
- **The file format check** in this engine came after recovery. The comment there
  said that this changes nothing but the time of the write. That is not true with
  this format, and step 1 has corrected both.

## What was not checked

- That no program outside this repository reads `PAGE_N_HEAP` or the directory.
- The removal of an only child is modelled in `spec/`, but not implemented. The model has
  no bytes, so step 5 of the removal, the check of the space, is an argument. It does have
  the split without a row that this step makes. Row locks and free bits aren't in it.
- The search was tried in the benchmark, but nothing else of the format was built: no
  redo, no tree, no merges.
- The size limits are an argument on paper. Definitions that are valid today can exceed
  them, for example a secondary index on one column of 4,000 bytes. How common that is
  isn't known.
- That older builds behave after a crash as described was read from the code and not
  run.
- Row locks with a high key: the argument in blink-split.md was read again, not
  tested.
- The changes for loom in step 8 weren't looked at.
