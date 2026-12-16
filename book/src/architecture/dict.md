# dict: the data dictionary

See [The data dictionary](../concepts/dictionary.md) for concepts.

## Current state

- `dict0types.rs` — `Index` (id, root page id, owning table, type, `n_uniq`, fields),
  `IndexId`, `Column`, and helpers to build node-pointer and search tuples.
- `dict0table.rs` — `Table` and `TableId`: columns, finding columns by name or
  position, and `add_system_columns` (`DB_ROW_ID`, `DB_TRX_ID`, `DB_ROLL_PTR`).
- `dict0dict.rs` — `Dict`, an in-memory cache with `tables` (by name) and
  `tables_by_id` maps behind a mutex.
- `dict0store.rs` — an empty placeholder.

Nothing is persisted: there is no dictionary header, no `SYS_*` tables, no
bootstrap and no loading of tables at startup.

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
