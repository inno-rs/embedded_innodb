# dict: the data dictionary

See [The data dictionary](../concepts/dictionary.md) for concepts.

## Current state

- `dict0mem.rs`: the 1.0.6 objects. `DictTable` (`dict_table_t`), `DictCol`,
  `DictIndex` (`dict_index_t`), `DictField` and `DictForeign`, the
  `DICT_CLUSTERED`/`DICT_UNIQUE`/`DICT_TF_*` flags and the type size helpers.
  An index is built twice, as in 1.0.6. First comes a *prototype* with only the
  user fields (`DictIndex::new_proto`, `dict_mem_index_create`). Then comes the
  *internal representation* that the cache keeps
  (`dict_index_build_internal_clust` / `_non_clust`):
  - A clustered index gets `DB_ROW_ID` (only if it is not unique), `DB_TRX_ID`
    and `DB_ROLL_PTR` after the user fields, then the remaining columns.
  - A secondary index gets the clustered key fields it does not yet contain.

  `n_uniq`, `trx_id_offset`, `fixed_len`, `n_nullable` and `ord_part` are
  computed as in 1.0.6. The system columns are the *last* three columns of a
  table. They are added when the table enters the cache
  (`dict_table_add_system_columns`).
- `dict0dict.rs`: `DictSys` (`dict_sys_t`), the cache. It keeps a name hash, an
  id hash, an LRU order and the foreign key constraints. Cached objects are
  immutable `Arc` snapshots. A change (add or remove an index, rename, new id)
  publishes a new snapshot. The open-handle count, the foreign key check count
  and the statistics live in `TableShared`, which every snapshot of a table
  shares. Latches:
  - an internal short mutex for the hash tables, never held across `.await`;
  - `mutex_enter` (`dict_sys->mutex`), an async mutex that serializes loading
    and DDL;
  - `lock_data_dictionary` / `freeze_data_dictionary` (`dict_operation_lock`
    in X / S mode).

  Adding a duplicate table fails with `DB_DUPLICATE_KEY` and leaves the cached
  table untouched.
- `dict0err.rs`: `DictErr`, the `db_err` codes the dictionary returns, with
  their `ib_err_t` values.
- `dict0boot.rs`: the dictionary header page (page 7) and its id counters.
- `dict0types.rs` / `dict0table.rs`: the legacy `Index`/`Table` descriptors and
  the interim `Dict` cache that the B-tree, page and record code still uses.
  The integration step moves those users to `DictIndex` and `DictSys` and then
  removes them. (`Table` still puts the system columns first, unlike 1.0.6.)

1.0.6 has no table auto-increment counter in the dictionary. `dict_table_t`
has no autoinc field, and the embedded API has no autoinc calls.

## Target design

- **Dictionary header** page in the system tablespace with the row id, table id,
  index id and space id counters and the root pages of the system indexes, laid
  out exactly as in 1.0.6.
- **Bootstrap** (`dict_create`) on a fresh database: create the header and the
  B+trees for `SYS_TABLES`, `SYS_TABLES.ID_IND`, `SYS_COLUMNS`, `SYS_INDEXES`,
  `SYS_FIELDS`.
- **Boot** on an existing database: hard-wire the system table definitions, open
  their trees from the header, and load user tables lazily (`dict_load_table`)
  by scanning the system tables.
- **DDL** (`ib_table_create`, `ib_index_create`, drop, rename, truncate) as row
  operations on the system tables inside a transaction holding the dictionary
  latch exclusively.
- The cache gets reference counting so that a table in use cannot be dropped
  (`DB_TABLE_IS_BEING_USED`).
