# Normalised keys

A search in a B+tree compares its key with many records. In the format of 1.0.6,
each comparison looks at the types of the columns. A **normalised** key is written
so that its plain bytes already have the right order, and then `memcmp` is enough.

This page describes that second key format. The chapter
[Normalised keys](../keys.html) shows the same step by step, and lets you encode
keys of your own. The design is in
[`docs/design/normalized-keys.md`](https://github.com/inno-rs/embedded_innodb/blob/main/docs/design/normalized-keys.md).

## Comparing by type

`page_cur_search_with_match` halves the page directory and then walks through one
group. For every record it looks at, it

1. works out where the fields are (`rec_get_offsets`),
2. checks both fields for SQL NULL,
3. looks up the type, which decides how to compare,
4. compares the bytes, one at a time for most types (`cmp_dtuple_rec_with_match`),

and repeats steps 2 to 4 until a field differs. It skips the fields and bytes that
are known to match on both sides, but the offsets have to be found every time.

With normalised keys, the types are looked at once, when a key is encoded. The rest
is `rem0key::cmp_key`, which compares 8 bytes at a time.

## The encodings

`KeyCol::encode` in `src/rem/rem0key.rs` writes one column. Bytes are in
hexadecimal.

| Kind | Used for | Key bytes | Example |
|---|---|---|---|
| `Raw` | integers, `CHAR(n)` and other fixed lengths | the stored value | unsigned 60: `80 00 00 3C` |
| `Float`, `Double` | floats | big-endian; sign bit flipped, or all bits if negative | -1.5: `40 3F FF FF` |
| `Binary` | `BLOB` | `00` becomes `00 01`; ends with `00 00` | `61 00`: `61 00 01 00 00` |
| `PadText` | `VARCHAR` | a space becomes `20 00` or `20 02`; ends with `20 01` | `'a b'`: `61 20 02 62 20 01` |
| `Decimal` | numbers stored as text | sign, number of digits (2 bytes), digits; inverted after the sign if negative | `'-7'`: `00 FF FE C8` |

A column that may be NULL has one more byte in front: `00` for NULL, with nothing
after it, or `01` and then the value.

The order is always the one of the typed comparison, including its surprises. The
API of 1.0.6 flips the sign bit of integers for `UNSIGNED` columns and not for signed
ones, so a signed -1 sorts after 1. `Raw` copies the stored bytes and keeps that
order.

### Why a space needs three cases

Text is compared as if the shorter value were filled up with spaces. So the end of a
text stands for spaces without end. A real space is equal to it so far, and the next
character that isn't a space decides:

| Bytes | Meaning | Example |
|---|---|---|
| `20 00` | a space, then something smaller than a space | `'a \t'` |
| `20 01` | the end | `'a'`, and also `'a '` |
| `20 02` | a space, then something larger than a space | `'a b'` |

The three texts sort in this order. Spaces at the end are dropped before encoding,
which makes `'a'` and `'a '` equal.

## Several columns

`('ab', 'c')` and `('a', 'bc')` must not give the same bytes. That is why values of
varying length have an end mark. The encodings are **self-delimiting**: no encoding
of a column is the beginning of another one. If two keys differ, they differ within
the first column that isn't equal, and what follows has no influence.

The fields of a record lie next to each other, so the whole key compares as one
string of bytes that starts at the record origin. No field offsets are needed.

## The restore field

Some encodings lose something that doesn't count in the order:

- `PadText`: the number of spaces at the end,
- `Float` and `Double`: whether a zero was `-0.0`,
- `Decimal`: the characters before the first digit that counts.

If an index has such a column, its leaf records have one more field at the end, which
holds this for all key columns. Zeros at its end are left out, so it is empty for a
key that has lost nothing.

It can't be placed after each column, because `memcmp` would compare it: `('Mira', 60)`
would sort before `('Mira ', 40)`. Node pointers don't have it. They only show
the way down, and nobody reads column values from them.

## Costs and limits

- Text gets 2 bytes longer, and 1 for each space inside it. A `BLOB` gets 2 bytes
  longer, and 1 for each zero. A decimal gets 3 bytes in front, and NULL-able columns
  1. Longer keys mean fewer records in a page.
- Values have to be decoded when they are read from the index.
- Text is ordered by its bytes. A collation would need a sort key in place of the
  text, and the text beside it. `memcmp` can't call a program's own compare function
  either, so `ib_set_client_compare` of 1.0.6 is gone.

- `BINARY` and `VARBINARY` keys are compared by their exact bytes. With typed keys the
  shorter value is filled up with spaces, so `'a'` and `'a '` are equal there and
  different here.

The search in a page takes about a third of the time with an `INT` key. Whole reads
of a 17 GB table are 4 to 7 % faster, updates about the same, and scans level or
slightly slower. See the [results log](../performance/log.md).

## Two formats side by side

`DICT_NORMALIZED` in the type of an index says which format it has. An index keeps its
format until it is built again. `INNODB_KEY_FORMAT` in the environment chooses the
format of new indexes, `normalized` by default or `typed`. It is read at the start and is not
an `ib_cfg` variable. In Rust there is also `Engine::startup_with_key_format`.

| Keeps typed keys | Because |
|---|---|
| Indexes from files of 1.0.6 | they don't have the flag. 1.0.6 refuses to load an index that has it |
| The system tables | the flags themselves are stored there |
| The insert buffer tree | it isn't the index of a table. Its entries are written the way their own index needs them |

In a clustered index only the key is encoded. The other columns hold plain values.

InnoDB in MySQL compares keys by type. MyRocks stores keys that `memcmp` can order,
and keeps what they lose in
[`unpack_info`](https://github.com/facebook/mysql-5.6/blob/fb-mysql-8.0.32/storage/rocksdb/rdb_datadic.cc).
