# Normalised keys

Index keys are stored so that `memcmp` orders them. The types are looked at
once, when a key is encoded, and not in every comparison.

## Two key formats, one flag per index

`DICT_NORMALIZED` (16) in `SYS_INDEXES.TYPE` says which format an index has:

| Format | Key fields hold | Compared by | Used for |
|---|---|---|---|
| **normalised** (default) | `KeyCol::encode` of the value (`rem0key`) | `cmp_key`: one `memcmp` | every new index of a user table |
| **typed** (1.0.6) | the value | field by field, by type (`rem0cmp`) | files of 1.0.6, the system tables, the insert buffer tree |

The engine setting `SrvConfig::key_format` (environment: `INNODB_KEY_FORMAT`,
`normalized` or `typed`) chooses the format of *new* indexes. Existing indexes
keep theirs, so both kinds can be open at once. 1.0.6 refuses to load an index
with the flag.

## Records

An index keeps its fields and their positions. For a normalised index:

- **Key fields** hold encoded values: the first `n_uniq` fields of a clustered
  index, and all fields of a secondary index. SQL NULL is encoded, so a key
  field is never NULL in the record header. In the `IndexDef`
  (`FieldDef::encoded`) they are `NOT NULL` and either `DATA_INT` of
  `KeyCol::fixed_len()` bytes or, if the length varies, `DATA_BLOB` with
  `DATA_BINARY_TYPE`. The typed comparison pads neither, as it would
  `DATA_BINARY`, so it agrees with `memcmp` for a prefix of a value too.
  `DATA_INT` can't be used for variable lengths: the insert buffer, the record
  validation and the tuple conversion derive a fixed length from it.
- **Other fields** of a clustered index hold the plain value, as before.
- If a key column is lossy (`KeyCol::is_lossy`), leaf records have **one more
  field at the end**, the *restore* field: the restore bytes of all key columns
  in order, trimmed (`trim_restore`). It is never compared and is not in node
  pointers. `DictIndex::fields` does not list it; `IndexDef::fields` does
  (`IndexDef::restore`).

The encoding of a column must not change while an index exists. So `RowIndex`
cuts the charset off `prtype` before it derives a `KeyCol`, and nothing else in
a `RowIndex` that the format depends on looks at it.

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

`row0key` has these conversions. "Does the key contain NULL" must look at the
encoding (`RowIndex::is_null`).

## Searches

A search tuple holds plain values; `SearchKey` encodes them for the index
searched. Two kinds of value have no exact encoding:

- One that can't be in the column (a wrong length in a fixed-length column,
  NULL in a `NOT NULL` one). The key ends at that field, and the search mode is
  adjusted by which side of the matching records the value sorts on.
- A prefix of the last value (`ExactPrefix`). The search is positioned with the
  encoded prefix; whether a record matches is decided on its decoded value.

## Updates and undo

`UpdNode::update` holds **plain** values: it is applied to rows, and to
clustered records, whose non-key fields are plain. A change of any byte of a
clustered key column, also from `'a'` to `'a  '`, is a delete mark and an
insert, never an update in place. A cascade may list a key field whose value
stays the same; `stored_update` leaves it out.

Undo records hold **stored** fields: the row reference is the encoded key, and
the old values are copied from the record. Only when an insert reuses the
delete-marked record of an equal key does an update contain the restore field
(`TRX_UNDO_UPD_DEL_REC`); its old value is then in the undo record, so that
rollback and old versions get the old key value back. The restore field is
always among the ordering fields that purge reads.

## Long keys

An encoding may be longer than its value: at worst twice as long and 3 bytes.
The size checks when an index is created look at the values. An insert whose
encoded key is so long that two node pointers don't fit on a page fails with
`DB_TOO_BIG_RECORD`.

## Redo log and insert buffer

A redo index description with one field after the unique ones is that of a
secondary index with a restore field (a clustered index has at least two, the
system columns). An insert buffer record marks the restore field with a bit in
its type info. Neither can be read by 1.0.6, which refuses the index anyway.

## Differences from the typed order

`VARBINARY` and `BINARY` keys are compared as exact bytes. The typed
comparison of records pads them with spaces, because it cuts off the charset
that says not to (1.0.6 does the same), so there `a` equals `a` followed by a
space. The new format doesn't copy that. A change to `KeyCol` must not depend
on anything in `prtype` that differs between a new table and the same table
after a restart (`SysColumnsRow::loaded_prtype`).
