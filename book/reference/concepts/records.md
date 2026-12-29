# Records: redundant and compact

The chapter [A page](../page.html) explains the idea. This page is about what is in a record,
and [Record format](../on-disk/records.md) has the bytes.

A **physical record** is a row (or index entry) as it sits inside an index page.
Embedded InnoDB 1.0.6 supports two row formats, selected per table:

| | Redundant ("old style") | Compact ("new style") |
|---|---|---|
| Extra header bytes | 6 | 5 |
| Field lengths | end offsets of *every* field, 1 or 2 bytes each | lengths of *variable-length* fields only |
| NULLs | a flag bit in each field's offset | a bitmap of nullable columns |
| Next-record pointer | absolute offset in the page | relative offset from this record |
| Page infimum at | byte 101 | byte 99 |

The original 1.0.6 also supports the Barracuda formats (dynamic and compressed);
the compatibility target and its priority order are tracked in
[`docs/compat/ON_DISK.md`](https://github.com/inno-rs/inno-rs/blob/main/docs/compat/ON_DISK.md).

## The record origin

A record pointer in InnoDB points at the **origin**: the boundary between the
header (which grows *backwards*, towards lower addresses) and the field data
(which grows forwards). Reading "the next-record pointer" means reading 2 bytes
*before* the origin.

```text
   lower addresses                                   higher addresses
   ... | field lengths / null bitmap | extra header | field 0 | field 1 | ...
                                                   ^
                                                record origin
```

## The extra header

Both formats store, in the extra bytes immediately before the origin:

- **info bits** — the *delete mark* and the *min-rec* flag,
- **n_owned** — how many records this record "owns" in the page directory (non-zero
  only for the last record of each directory group),
- **heap_no** — the record's ordinal in the page heap; lock bitmaps are indexed by
  it, and it never changes while the record stays on the page,
- **next** — pointer to the next record in key order.

The redundant format additionally stores the number of fields and a flag saying
whether the field offsets are 1 or 2 bytes wide. The compact format stores a
3-bit record status instead (ordinary, node pointer, infimum, supremum).

## Infimum and supremum

Every index page has two system records that bound the key space: **infimum**
(smaller than every key) and **supremum** (larger than every key). The singly
linked list of records starts at infimum and ends at supremum.

## Externally stored columns

A record must fit in about half a page so that a page holds at least two
records. Long `BLOB`/`TEXT`/`VARCHAR` values are therefore stored partly or
wholly off-page in a chain of BLOB pages; the record keeps a 20-byte external
reference (space, page, offset, length).

The large values of a row may be larger than the redo log. Each of their pages is
stored in a [step](https://github.com/inno-rs/inno-rs/blob/main/docs/design/synchronous-core.md)
of its own, with its own room in the log. The page of the row isn't latched
between two steps, so a checkpoint can move on meanwhile. If the statement fails
or the process ends on the way, the rollback finds the pages that are stored
through the reference, and frees them. Before the engine worked in steps, all of
it had to fit into the log at once, and a larger row got `DB_TOO_BIG_RECORD`.
1.0.6 stores such a value, too, but may overwrite log that recovery needs.

## Logical rows vs physical records

In memory, rows are handled as **tuples** (`dtuple_t` in C, `DTuple` here): an
array of typed fields with a type descriptor (main type, precise type, length,
flags) per field. Converting between a tuple and a physical record, and comparing
a tuple against a record, is the job of the record layer (`rem`). Comparison is
type-aware: integers are stored big-endian and compared byte by byte, text is
padded with spaces, floats compare as numbers. (Keys in the newer format are
encoded so that none of this is needed, see
[Normalised keys](../architecture/normalized-keys.md).)
