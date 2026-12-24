# Normalised keys

Index keys are stored so that `memcmp` orders them. The types are looked at
once, when a key is encoded, and not in every comparison.

## Two key formats, one flag per index

`DICT_NORMALIZED` (16) in `SYS_INDEXES.TYPE` says which format an index has:

| Format | Key fields hold | Compared by | Used for |
|---|---|---|---|
| **normalised** (default) | `KeyCol::encode` of the value (`rem0key`) | `cmp_key`: one `memcmp` | every new index of a user table |
| **typed** (1.0.6) | the value | field by field, by type (`rem0cmp`) | files of 1.0.6, the system tables, the insert buffer tree |

The engine setting `key_format` (environment: `INNODB_KEY_FORMAT`,
`normalized` or `typed`) chooses the format of *new* indexes. Existing indexes
keep theirs, so both kinds can be open at once. 1.0.6 refuses to load an index
with the flag.

## Records

An index keeps its fields and their positions. For a normalised index:

- **Key fields** hold encoded values: the first `n_uniq` fields of a clustered
  index, and all fields of a secondary index. SQL NULL is encoded, so a key
  field is never NULL in the record header. In the `IndexDef` they are
  `DATA_BINARY`, `NOT NULL`, with `fixed_len = KeyCol::fixed_len()`.
- **Other fields** of a clustered index hold the plain value, as before.
- If a key column is lossy (`KeyCol::is_lossy`), leaf records have **one more
  field at the end**, the *restore* field: the restore bytes of all key columns
  in order, trimmed (`trim_restore`). It is never compared and is not in node
  pointers. `DictIndex::fields` does not list it; `IndexDef::fields` does.

The encodings are self-delimiting and the fields are contiguous, so the key
fields of a record compare as one byte string, starting at the record origin,
without computing field offsets.

## Where values are converted

`RowIndex` owns the `KeyCol`s. Plain values exist in rows (`row_build`) and
API tuples; encoded ones in index entries, records, row references, undo
records and the insert buffer. Conversions happen only

- row or API tuple to entry: `row_build_index_entry`, search tuples, row
  references built from a row;
- record to row or API tuple: `row_build`, `read_tuple`;
- between two indexes, where the same column may be encoded differently:
  secondary record to clustered reference, foreign key checks.

"Does the key contain NULL" must look at the encoding (`KeyCol::is_null`).

## Differences from the typed order

`VARBINARY` and `BINARY` keys are compared as exact bytes. The typed
comparison of records pads them with spaces, because it cuts off the charset
that says not to (1.0.6 does the same), so there `a` equals `a` followed by a
space. The new format doesn't copy that. A change to `KeyCol` must not depend
on anything in `prtype` that differs between a new table and the same table
after a restart (`SysColumnsRow::loaded_prtype`).
