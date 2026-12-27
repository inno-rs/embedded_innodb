# Prefix and suffix truncation

Status: **built, see [the plan](#the-plan).** This is step 2 of
[#799](https://github.com/inno-rs/inno-rs/issues/799). It builds on
[page-format.md](page-format.md), whose format is called the *prefix format* here. The
new one is called the **truncated format**.

- **Prefix truncation:** a page knows both limits of its keys. What the two have in
  common, all keys of the page have in common. It is left out of the records.
- **Suffix truncation:** a limit, and so a key in an inner page, only has to separate two
  leaves. It ends at the first byte that differs.
- **Heads that differ:** the 4 bytes in a slot of the directory begin where the keys of
  the page begin to differ.

## Decisions

| Question | Answer |
|---|---|
| Which bytes are left out? | The first `P` bytes of each key. `P` is what both limits of the page have in common, and may end inside a field |
| One length or two? | Two. The heads in the slots begin after `P` bytes and after up to 32 more that the records share |
| Where is the low key? | Below the high key, without the bytes that both have in common |
| How is a separator cut? | It stays a valid key with all its fields. This needs no new format |
| Does the split point move? | No |
| Marks in the slots, a slot for each record? | Neither |
| When may two pages merge? | If they are at most three quarters full afterwards, counted with the new `P` |
| Format number | 3, for the pages that leave bytes out |

[The count](#the-count) is behind most of these. **The gain is in secondary indexes and
long keys whose rows arrive in no order.** Rows that arrive in order gain almost nothing,
see [there](#rows-that-arrive-in-order).

## The bytes of the page

Only the last part of the page changes. All numbers are big-endian.

```
 16376  FIL trailer (8 bytes)
 16336  the tail (40 bytes, fixed)
 16336 - K        the high key: K bytes, K = 0 if there is none
 16336 - K - L    the rest of the low key: L bytes
 16336 - K - L    end of the directory: slot n is at 16336 - K - L - 6 (n + 1)
```

**The tail**

| Offset | Bytes | Prefix format | Truncated format |
|---:|---:|---|---|
| 16336 | 32 | the shared prefix, then zeros | `skipped`: the bytes that come after the `P` bytes in every record, then zeros |
| 16368 | 1 | its length | its length `S`, 0 to 32 |
| 16369 | 1 | flags | flags |
| 16370 | 2 | `K` | `K` |
| 16372 | 2 | size of the header of the high key | `P`, the number of bytes that are left out of each record |
| 16374 | 2 | 0 | `L` |

| Flag | Name | Meaning |
|---:|---|---|
| 1 | `UNFINISHED` | the right neighbour has no node pointer yet, as today |
| 2 | `TRUNCATED` | the page has the truncated format. Set when the page is created, and never changed |
| 4 | `LOW_UNKNOWN` | the page has a lower limit, but had no room to store it |

Bit 14 of `PAGE_N_HEAP` is set as in the prefix format. So `page_has_prefixes` is true
for both, and `page_is_truncated` tells them apart. Page functions take the format from
the page and never from the index, as before.

### The limits

A limit is a **string of bytes** without a record header: the bytes of a normalised key.
Limits are compared as `memcmp` does it, and a string sorts before all longer ones that
begin with it.

**Every field of a limit is there and closed.** A split that somebody else finishes, also
after a crash, has only the high key to build the node pointer from, and a node pointer
has the length of each field in its header. A backward scan needs a search key, too.
`KeyCol::encoded_len` finds the end of each field. Comparisons don't rely on this, so a
limit that ends inside a field would only need another way to build node pointers.

- The **high key** is stored whole. Its first `P` bytes are the bytes that are left out
  of the records, so these are not stored anywhere else.
- The **low key** is the first `P` bytes of the high key, followed by the `L` bytes of
  its rest.
- There is no high key if `K` is 0. A limit is never empty, because it is above a key.
- There is no low key if `P` and `L` are both 0.

A key `k` belongs to the page if `low <= k < high`. **The limits needn't be keys of
rows**, and nobody may read columns from them.

**`P` is at most what the two limits have in common**, and 0 if one of them is missing.
It may be less. Until splits and merges set it, it is always 0. Then the rest of the low key is
the whole low key, and the format doesn't change when they begin to use `P`.

Every key of the page begins with the first `P` bytes of the high key: a key between two
strings that begin with the same bytes begins with them, too. That also holds for
separators that were cut short.

**A low key that doesn't fit.** Two limits need more room than one, and the rule for
long keys (`2 m + h <= C`) would become `2 m + 2 h <= C`. With keys of 3,072 bytes, leaf
records could then have only 4,960 bytes and not 6,500. Tables that are valid today would
be refused. Instead, a page that has no room for its low key sets `LOW_UNKNOWN` and
`L = 0`. **`P` stays right without the low key**, because the bytes are in the high key.
Whoever needs the low key to compute a new `P` takes the first `P` bytes of the high key
in its place. That gives a `P` that can be too short, but never too long. So there is one
function, `page_get_low_key`, which returns these bytes and says whether they are the
whole low key. Only the validation has to ask. A split leaves the low key out from the
beginning if the new row has room on its page only without it. The split point is chosen
by the old rule, without the low keys. With `LOW_UNKNOWN`, the old rule is enough
for every split: the same argument holds, with the shorter records.

`S` and `P` are **two lengths**, because they answer different questions. `P` must not
change when a row comes in, so it comes from the limits. `S` only helps the search. It
comes from the records and gets shorter if a record needs it, as the shared prefix does
today, and then all heads are computed again. The root and the pages at both ends of a
level have `P = 0`, and `S` works there as today. The head in a slot has the 4 bytes that
come after the first `P + S` bytes of the key.

### The records

**A record on a page has the bytes of its key from byte `P` on.** Everything else is as in
the prefix format:

- The key fields are stored back to back at the record origin. What is left out can end
  in the middle of a field, or cover several.
- **The lengths in the record header are those of the whole fields.** So `rec_key_len`
  gives the length of the whole key, and on the page the key has `P` bytes less. A field
  behind the key begins `P` bytes earlier than the header says.
- **A record outside of a page is always whole.** That goes for every buffer that a
  record is copied to, for tuples, and for undo records. Functions that take a page have
  another name than those that take a buffer.
- In the redo log, the record of an insert has the bytes as they are on the page.
- The first pointer of a level (`REC_INFO_MIN_REC_FLAG`) is on a page without a low key,
  so it is always whole.

**Inner pages** store a separator that was cut short **as a valid key**: the field that
differs is cut after the first different byte and closed with its terminator, and later
fields get their shortest encoding. The records need no change at all, and the prefix
format may have such separators, too.

The alternative was one string of bytes without fields, which ends at the first byte that
differs. That needs a second description of the index for inner records, in memory and in
the redo log. [The count](#the-count) shows what it would add: up to 40 % fewer inner
pages in small indexes, but often nothing, and inner pages are 0.1 to 1 % of a tree. So
it isn't built. It would only change inner records, and can come later with a flag of its
own.

### Comparing with a limit

`TupleKey::is_complete` asks the record whether the last field of a short search key is
whole. A limit has no fields, so in the truncated format **the search key has to know it
itself**, when it is made. Then, for a limit `h` and a search key `k`:

- If they differ at some byte, that byte decides.
- If `h` is a beginning of `k`, or equal to it, `k` is above or equal: it counts as equal
  only if both have the same length.
- If `k` is a proper beginning of `h`, then `k` stands for all keys that begin with it.
  `PAGE_CUR_L` and `PAGE_CUR_GE` stay on the page. `PAGE_CUR_LE` and `PAGE_CUR_G` go
  right if the last field of `k` is whole, and stay otherwise. That is what a comparison
  with a record gives today.

### The slots

They keep their bytes: 4 of the key, 2 for the pointer. Two ideas were counted and left
out:

- **A mark that the key ends within the 4 bytes.** Then an equal head could decide. But
  only one separator can be equal to the head of a search key, so it saves no measurable
  number of reads.
- **A slot for each record in inner pages.** It saves about 3 reads in a page with short
  keys, but only 1 of 6 to 8 with long ones. It costs the room of 6 to 24 % of the
  separators, and the child page number has to be read from the record in any case.

## Redo

| Record | Number | Content |
|---|---:|---|
| `MLOG_PAGE_CREATE_TRUNCATED` | 54 | none, like 52. `P`, `K`, `L` and `S` are 0, the flag is set |
| `MLOG_PAGE_SET_LIMITS` | 55 | the description of the index, then flags (1 byte), `P` (2), `K` (2), `L` (2), the high key, the rest of the low key |

- Number 53 is only for pages in the prefix format.
- Both limits are always set together, by one function, `page_set_limits`. **If `P`
  changes, it rebuilds the page:** it writes all records again, in their order, with the
  new `P`, as reorganising does. Replay calls the same function, so the bytes are the
  same. This is why the record needs the description of the index. The function changes
  nothing and says so if the result has no room.
  [Below](#a-page-that-is-rebuilt) is what else belongs to it.
- **A new page gets its limits before its first record.** Then its records are written
  only once, and the replay of an insert finds the right `P` on the page.
- Clearing `UNFINISHED` changes one byte, and is logged with `MLOG_1BYTE`.
- `MLOG_COMP_REC_INSERT` and `MLOG_COMP_LIST_END_COPY_CREATED` describe bytes on the
  page. Copying between two pages with another `P` writes each record anew.
- `MLOG_COMP_PAGE_REORGANIZE` keeps the tail, both limits and `P`.

## The format number

- The index gets a new bit in `SYS_INDEXES.TYPE`, `DICT_TRUNCATED_PAGES`, 64. It is valid
  only together with `DICT_PREFIX_PAGES`.
- The file format number of the database is **3**. While the format was being built, it was
  **26**, and only unit tests could create such a database, as with 25 for the prefix
  format. The finished engine refuses 26. The first index in the new format sets it before its first page is created,
  with the same function.
- The setting `page_format` has the value `truncated`. The default stays `plain`.
- Indexes in the prefix format stay as they are, and readable. A page never changes from
  one format to the other.

**Allowed without the new number,** for all indexes in the prefix format:

- separators that are shorter but still valid keys, with all their fields. They keep the
  two rules of page-format.md: a high key is above all keys on the left and not above
  any on the right, and nobody reads columns from it;
- a split point beside the middle;
- everything that doesn't change the bytes of a page.

Everything else needs a page with the flag `TRUNCATED`.

## Who sets the limits

| Change | Left page | Right page |
|---|---|---|
| Split at `s` | keeps its low key, `s` becomes its high key | `s` becomes its low key, it takes over the old high key |
| Merge | keeps its low key, takes over the high key of the right one | is freed |
| Shift, inner pages only | the new separator becomes its high key | and its low key |
| Raising or lifting the root | the root has no limits | |

A split never makes `P` shorter, so no record grows. **A merge and a shift can.** The
size of all records with the new `P` is computed first, and the merge is done only if the
result fits by the rule of today (at most three quarters full). `merge` and `shift` in
`src/btr/btr0merge.rs` use the bytes that the records have on their old page in four more
places, also when they decide to reorganise. All of them need the new size.

Only the split of a leaf makes a separator. The split of an inner page takes the key of
one of its node pointers as it is, because it has to separate the leaves below, too.

## A page that is rebuilt

If `P` changes, the records of a page get new places and new heap numbers.
`btr_set_limits` in `src/btr/` calls `page_set_limits` and does what
`btr_page_reorganize_low` does today:

1. **It increments the modify clock,** so that no stored cursor uses its old position.
2. **It moves the record locks.** `page_set_limits` returns the map from old to new heap
   numbers, and `move_reorganize_page` takes it, before the page is changed again. The
   infimum and the supremum keep their numbers, so gap locks on the supremum stay where
   they are.
3. **What stays:** the FIL header, `PAGE_MAX_TRX_ID`, the level, the index id, the segment
   headers, `UNFINISHED`, and in each record the info bits, so delete marks and
   `REC_INFO_MIN_REC_FLAG`.
4. **The caller sets the free bits of the insert buffer** after the last change of the
   page, from the room that it has then. After a split, that is more than before.

**The order in a split.** The new page gets its limits, then its records, and the locks
move with `move_rec_list_end`. They are deleted from the old page. Only then the old page
gets its new high key, is rebuilt, and its remaining locks move by the map. Last, the
locks of the supremum are updated as today (`lock_update_split_right`).

**The order in a merge.** The left page gets the new limits first, and its own locks move
by the map. Then the records of the right page are copied, each one written anew, and
their locks move with `move_rec_list_start`. This is the order that `lock_move_copied`
has for a page that was reorganised on the way. The free bits only go down.

**Reads without a latch** can see `P`, `K` and `L` of one moment and records of another.
The version check rejects the result, but only after the read. So `page_left_out` returns
nothing if `P` is larger than `K`, or if the limits don't fit on the page. The offsets of
fields are computed so that they can't become negative, and every access to the page is
checked against its end, as it is today for a torn header.

**Sizes are computed under the latch, with the `P` of that moment:** in an insert, a merge
from the insert buffer, and a rollback that puts a longer version back. The insert buffer
counts the whole record when it reserves room, which is never less than the page will
need. If `P` gets shorter in a merge of two pages, the free bits go down in time, because
a page with buffered changes gets them before anything else is done to it. A rollback can
split the page, as today. Whether a column is stored externally depends on the size of
the **whole** record. Otherwise a record could outgrow its page when `P` gets shorter.

## Who needs whole keys

All places that read a key as a slice of the page, on `main` after batch 55. Since only
normalised keys can be in the new format, compressed pages, the insert buffer tree and the
dictionary are out.

| | Places |
|---|---|
| **Only compare** (7) | `search_normalized`, `search_typed`, `search_salvaged`, the split points (`btr_blink_split`, `btr_page_get_sure_split_rec`, `btr_page_insert_fits`), `move_below` and restoring a position in `btr0pcur.rs`, `btr_validate_level`, `page_validate` |
| **The whole key** (6) | `rec_copy_prefix_to_dtuple`, `RecCopy::from_buf`, `row_rec_to_index_entry` (updates that don't fit in place), `undo_modify_low`, `page_rec_key`, `rec_print` |
| **Records that change pages** (5) | `page_copy_rec_list_end` and `_start`, `page_copy_rec_list_end_to_created_page`, `page_cur_insert_rec_low`, reorganising |
| **Only sizes** (7) | the three split points, `btr_page_fit_split_rec`, `need_and_room` and `shift` in `btr0merge.rs`, `max_node_ptr_size`, `rec_get_converted_size` |
| **Only columns behind the key** | child page number, `DB_TRX_ID`, `DB_ROLL_PTR`, external columns, updates in place |

The whole row layer takes its records from `RecCopy::from_buf`. If that returns whole
records, then rows, undo, purge, foreign keys, the row cache and the C interface don't
change.

## What a stored low key makes easier

- `btr_validate_index` can check a page alone: each record, and each neighbour, against
  both limits.
- A page has a range of its own, so a search that came to a wrong page can see it.
- A backward scan doesn't need it. It has the limit from its descent
  ([page-format.md](page-format.md#is-the-lower-limit-stored)).

## What page-format.md said against the limits

*"The root and the pages at both ends of a level have no limits, or only one. Limits also
share less than the records do. And a page would have to store the lower one."* All
three are still true, and they are why the heads keep a length of their own. But they
only speak against the limits as the source for the **search**. For leaving bytes out,
the records are the wrong source: one insert would make all others longer. The low key
costs 5 to 21 bytes on most leaves, and up to 37 for URLs.

Of the two rules for short separators, one is broken in one place today: `move_below`
in `src/btr/btr0pcur.rs` treats the limit as if it were the first key on the right. The
part `short-separators` changes that.

## The count

Real trees were loaded, and a model of the split was run on the same keys in the same
order. Its page counts for today's format are within 3 % of the engine's on leaves, and within
one page on inner levels. 300,000 rows, 75,000 of 1 KB for
YCSB, 4 warehouses for TPC-C. Rows have 100 bytes behind the key where nothing else is
said. The URLs were made from paths of installed files, and the e-mail addresses from a
list of names. They are not real ones.

**Leaves, and all inner pages, compared with today:**

| Keys | Order | Today | Prefix only | Short separators only | Both |
|---|---|---:|---:|---:|---:|
| URL, secondary index | random | 2,882 + 32 | -50 %, -59 % | 0 %, -9 % | **-50 %, -62 %** |
| URL, primary key | random | 5,977 + 58 | -28 %, -43 % | 0 %, -16 % | **-29 %, -53 %** |
| UUID with time, secondary index | random | 1,487 + 9 | -27 %, -44 % | 0 %, -44 % | **-27 %, -44 %** |
| UUID with time, primary key | random | 4,524 + 17 | -7 %, 0 % | 0 %, -47 % | **-7 %, -47 %** |
| random UUID, secondary index | random | 1,504 + 9 | -5 %, 0 % | 0 %, -44 % | **-6 %, -44 %** |
| random UUID, primary key | random | 4,466 + 17 | 0 %, 0 % | 0 %, -47 % | **-1 %, -47 %** |
| e-mail address, primary key | random | 4,121 + 17 | -1 %, 0 % | 0 %, -47 % | **-1 %, -47 %** |
| (tenant, date, id) | random | 3,826 + 9 | -3 %, 0 % | 0 %, 0 % | **-3 %, 0 %** |
| YCSB, text key | random | 7,672 + 32 | 0 %, -28 % | -1 %, -47 % | **-1 %, -47 %** |
| YCSB, `BIGINT` key | random | 7,665 + 17 | 0 %, -35 % | 0 %, 0 % | **0 %, -35 %** |
| TPC-C, orders by customer | as loaded | 274 + 1 | -27 %, 0 % | 0 %, 0 % | **-27 %, 0 %** |
| TPC-C, customer by name | as loaded | 529 + 4 | -8 %, +25 % | 0 %, -25 % | **-9 %, -25 %** |
| TPC-C, order lines | random | 9,038 + 18 | -13 %, -6 % | 0 %, 0 % | **-13 %, -6 %** |
| TPC-C, order lines | as loaded | 6,376 + 12 | 0 %, 0 % | 0 %, 0 % | **0 %, 0 %** |
| URL, both indexes | rising | 6,203 + 45 | 0 %, 0 % | 0 %, -11 % | **0 %, -11 %** |

No tree lost a level. With so few inner pages, one page more or less is several percent.

**The length of a separator:** 46 bytes for a UUID in a secondary index, 15 as a valid key,
5 as a string of bytes. 40, 26 and 11 for a customer's name; 25, 11 and 9 for a YCSB text
key; 92, 80 and 76 for a URL. Keys of integers can't be cut as valid keys.

**A split point that moves** by up to a tenth of the records does nothing for valid keys:
the number of inner pages is nearly always the same, and leaves are often 1 to 2 % more,
8 % for e-mail addresses in a secondary index.

**The 4 bytes in the slots.** The share of records whose 4 bytes are equal to those of the
record before them, if they begin after what the records share up to 32 bytes as today,
after all of it, or after what the limits share:

| | Leaves | Lowest inner level |
|---|---|---|
| URL, secondary index, random | 98 / 85 / 86 % | 88 / 85 / 86 % |
| UUID with time, secondary index, random | 0 / 0 / 1 % | 21 / 21 / 40 % |
| random UUID | 2 / 2 / 2 % | 0 / 0 / 0 % |
| e-mail address | 63 / 63 / 63 % | 14 / 14 / 14 % |
| TPC-C, order lines | 90 / 90 / 90 % | 94 / 94 / 96 % |
| YCSB, `BIGINT` key, rising | 0 / 0 / 0 % | 0 / 0 / 18 % |

So the records are always at least as good as the limits. The limit of 32 bytes only hurts
URLs in leaves, and there `P` skips most of the common bytes from now on. **It brings
nothing for keys of several integers:** the bytes that differ are spread over the key, and
no 4 in a row tell the neighbours apart.

In inner pages with today's separators cut short, the 4 bytes alone decide 92 to 98 % of
the searches for UUIDs, 47 to 83 % for e-mail addresses, 3 to 7 % for URLs, and none in
TPC-C.

### Rows that arrive in order

The last page of a level has no high key while it fills up, so its records are whole. It
gets one when it is split at its end, and is full by then. Its records get shorter, but no
more rows come to it, so the room stays unused.

A way out was counted, too: when the last page is full, it gets a high key that no row
has, just above what its rows have in common, and an empty page to its right. Then it can
go on filling up. For rows in order, this makes the leaves of the URL index 41 % fewer,
of the UUIDs with time in a secondary index 13 %, of the order lines 7 %. But it makes
those of the UUIDs with time as primary key 10 % **more**, because the next row that is
above the invented limit comes too soon. It needs no other format, so it is
left for later, with a better rule for the limit.

## Others

- [Bayer and Unterauer, *Prefix B-trees*](https://doi.org/10.1145/320521.320530) (1977)
  have both ideas: separators that are as short as possible, and leaving out what the
  limits of a page share.
- Graefe's [survey](https://doi.org/10.1561/1900000028) (2011) covers both, and calls the
  limits fence keys. Its text wasn't at hand for this document, so nothing is quoted.
- [*B-Trees Are Back*](https://www.cs.cit.tum.de/fileadmin/w00cfj/dis/papers/btrees-are-back.pdf)
  (2025) measures it: *"all keys within a node share the common prefix of its fences. Keys
  are stored with this prefix omitted"*. It stores the limits whole *"to simplify split
  and merge operations"*, and saves 7 to 64 % of the room, most of it for URLs. It looks
  for a short separator among some keys around the middle, but remarks that there is
  *"little motivation"* for this in the literature, and that one could as well look for
  limits that share more.
- **WiredTiger** cuts the keys of inner pages by default (`internal_key_truncate`:
  *"discarding unnecessary trailing bytes on internal keys"*). It compresses prefixes only
  on leaves, from one key to the next, and [not by
  default](https://source.wiredtiger.com/develop/struct_w_t___s_e_s_s_i_o_n.html).
- **SQL Server** leaves out a prefix for each column and page, but [only on
  leaves](https://learn.microsoft.com/en-us/sql/relational-databases/data-compression/page-compression-implementation).
- **PostgreSQL** cuts whole columns off its separators, and [chooses the split
  point](https://doxygen.postgresql.org/nbtsplitloc_8c.html) among a few near the middle.

## The plan

Each step can be merged on its own. Until step 6, no page leaves anything out.

| Step | What | New format? |
|---:|---|---|
| 1 | Short separators as valid keys, in leaf splits | no |
| 2 | Reading keys through functions that know `P`, which is 0 | no |
| 3 | The search in inner pages: halving instead of counting; `P` in the search | no |
| 4 | The format: flag, index bit, number 26, both limits, redo 54 and 55, validation | yes |
| 5 | Insert, updates and their redo with `P` | behind it |
| 6 | `page_set_limits` with a new `P`; splits, merges, shifts, reorganising | behind it |
| 7 | Scans, cursors and salvaging | behind it |
| 8 | Crash tests, Shuttle and benchmarks, then the number 3 | |

**Tests that step 6 needs:** a split and a merge that change `P` on a page with record
locks, among them waiting ones and gap locks on the supremum. A merge that only fits with
the old `P`. A crash after each mini-transaction. Leaf records of 4,000 bytes beside
limits of 3,068, with a new one of 6,500 between them.
