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
    in X / S mode). Purge and rollback hold it in S mode for each undo
    record, so that DDL can't free a tree they work in. 1.0.6 takes X for a
    rollback. If the transaction holds the latch itself, its rollback uses
    that one. The undo of rows of the system tables needs the X mode, because it
    frees trees. If the transaction holds the latch in S mode, the rollback
    gives it back, waits for the X mode, and changes that to the S mode again
    once the definitions are loaded. No other DDL can come in between, because
    the transaction keeps the DDL lock until it ends. 1.0.6 undoes these rows
    with the S mode, and only a debug build notices it.

  Opening a table that is in the cache takes only the short mutex
  (`table_open_cached`): the table is found and its open handle counted in one
  step, so whoever frees trees afterwards sees the handle. 1.0.6 takes
  `dict_sys->mutex` for that. As long as somebody has the X latch, a flag sends
  everybody who opens a table to `dict_sys->mutex`, because a DDL changes the
  cache in several steps. A table that has to be loaded, or that isn't committed
  yet, is also looked up with that mutex.

  A transaction remembers the tables that its DDL changes. When a rollback has
  undone the rows of such a change in the system tables, `reload_tables`
  (`dict0load.rs`) loads the tables again into a copy of the cache, which then
  replaces the cache. That happens before the next row of a user table is
  undone and before the locks are released. If a page can't be read then, the
  cache stays as it is and the rollback fails, as if it couldn't read an undo
  page. Otherwise a parent table would lose its constraint in the cache. Until
  the transaction ends, other transactions can't open a table that it created or
  renamed, or an index that it created (`DB_TABLE_NOT_FOUND`), but
  `ib_table_get_id` and `ib_index_get_id` find the ids. In 1.0.6 others can open
  them, and a rollback leaves the cache as it is.

  Adding a duplicate table fails with `DB_DUPLICATE_KEY` and leaves the cached
  table untouched.
- `dict0err.rs`: `DictErr`, the `db_err` codes the dictionary returns, with
  their `ib_err_t` values.
- `dict0boot.rs`: the dictionary header page (page 7) and its id counters.
  `DictHeaderOps` is how the dictionary reads the header, allocates table and
  index ids, and flushes the row id counter (`FspDictHeader` implements it over
  an `FspIo`). `dict_boot` puts the hard-coded SYS_TABLES (with CLUST_IND and
  ID_IND), SYS_COLUMNS, SYS_INDEXES and SYS_FIELDS in the cache. It also sets
  the row id counter to the stored value rounded up to 256, plus 256.
  `DictSys::get_new_row_id` writes the counter to the header whenever it hands
  out a multiple of 256.
- `dict0rec.rs`: the records of the system tables. `SysTablesRow`,
  `SysColumnsRow`, `SysIndexesRow`, `SysFieldsRow`, `SysForeignRow` and
  `SysForeignColsRow` build the rows exactly as `dict0crea.c` does. This covers
  several quirks:
  - the COMPACT bit in the high bit of `N_COLS`;
  - `TYPE` holds the table flags only beyond COMPACT;
  - `MIX_LEN` holds the `DICT_TF2` flags;
  - `CLUSTER_NAME` is SQL NULL;
  - `PAGE_NO` is `FIL_NULL` until the tree exists;
  - `POS` is `(i << 16) + prefix_len` when any field of the index is a prefix.

  The rows decode back with the `dict0load.c` rules.
  `rec_encode_redundant` / `rec_decode_redundant` convert a record between its
  fields and the physical REDUNDANT form. Unit tests compare the encoding with
  golden records from a C-created `ibdata1`.
- `dict0load.rs`: the loader (`dict_load_table`, `_table_on_id`, `_columns`,
  `_indexes`, `_fields`, `_foreigns`, `dict_get_first_table_name_in_db`). It
  reads through the `SysTableReader` trait, which scans one index of a system
  table by its first field. Where 1.0.6 asserts, the loader returns
  `DB_CORRUPTION`.
- `dict0sysmem.rs`: `MemSysTables`, an in-memory system table store for tests,
  and `PageSysTableReader`, which walks the system table B-trees in a
  tablespace image. The `c_oracle_dict_load` harness test uses the page reader
  on a database created by the C library, with tables of every format and
  several column types and indexes. Every loaded table must match
  `ib_table_get_id`, `ib_table_schema_visit` and `ib_index_get_id`. The rows
  that `dict0crea` would write for each table must equal the C rows, and every
  system record must re-encode to the same bytes.
- `dict0crea.rs` / `dict0ddl.rs`: native DDL without the internal SQL parser.
  `DictDdl` writes the same system table rows as the 1.0.6 SQL procedures:
  - `create_table` and `create_index` (`ddl_create_table`, `ddl_create_index`,
    `dict_create_index_tree_step`);
  - `create_or_check_foreign_constraint_tables`, which creates SYS_FOREIGN and
    SYS_FOREIGN_COLS at first startup. A unit test checks that their rows equal
    the records of a C-created `ibdata1`, including the ids and roots 46 to 49;
  - `add_foreigns_to_dictionary`, and `add_foreign_constraints`, the Rust
    entry point for creating constraints. It runs the checks of
    `dict_create_foreign_constraints_low`, writes the rows, then runs
    `dict_load_foreigns`;
  - `drop_table`, `drop_index`, `rename_table` (which also renames constraint
    ids as `RENAME_CONSTRAINT_IDS` does) and `truncate_table` (a new table under the
    same name, with new ids and trees, and the old one dropped);
  - `drop_database` and `create_database`.

  Every operation runs in the caller's transaction and needs the X latch
  (otherwise `DB_SCHEMA_NOT_LOCKED`). As in 1.0.6, freeing a tree is not
  undoable. `drop_index` and `drop_table` therefore free nothing. They move the
  SYS_INDEXES row to table id 0, which no table has. For a table with its own file
  only the row of the clustered index is moved, and stands for the file. The cached
  index or table is marked (`to_be_dropped`, `dropped`): statements leave it alone,
  but purge and rollback still use it. After the commit, once no cursor is open on
  the table, `free_dropped_index` frees the tree or deletes the file, and deletes
  the row. After a crash the next start finds the row.
  Rolling back a CREATE frees the new trees (`row0uins`). After the rollback of
  a `TRX_DICT_OP_TABLE` transaction, recovery drops what is left of the table
  (`cleanup_after_rollback`). If the rollback has to be tried again, it gives the
  dictionary latch back during the pause. The new tables stay hidden from others.

  The DDL code reaches the rest of the engine through these traits, which
  `DictAdapters` (below) implements unless another type is named:
  - `SysTableWriter`: row insert, delete-mark and update with undo, plus the
    in-place `PAGE_NO` write;
  - `BtreeOps`: tree create and free. `BtrBtreeOps` implements it over the
    B-tree code;
  - `DictTrx`: the transaction. `EngineDictTrx` implements it;
  - `DdlFil` / `DictFil`: single-table tablespaces;
  - `DictHeaderOps`: id allocation. `FspDictHeader` implements it.

  `MemSysTables` (with a per-transaction undo journal), `MemDictTrx` and
  `MemFil` implement the traits in memory for the tests.
- `dict0adapt.rs`: `DictAdapters`, the integration traits over a real engine.
  `DictAdapters::new(row_env, fil)` takes the row environment (its page
  environment, the buffer pool with the redo log, holds the system tables)
  and the tablespace registry of the pool.
  - `SysTableReader`: a persistent cursor scan under `BTR_SEARCH_LEAF`. It
    opens on the first record `>=` the key (`btr_pcur_open_on_user_rec`) and
    stops at the first record past it in the collation order of the column.
    It reads the newest version without record locks, as `dict0load.c` does.
  - `SysTableWriter`: `row_insert_for_client` / `row_update_for_client` on
    the system tables in the DDL transaction, with undo logging and record
    locks. An update whose clustered key changes (RENAME, TRUNCATE's new
    table id) is a delete-mark plus insert, as `row_upd_clust_rec_by_insert`
    does. The `PAGE_NO` write is in place (`MLOG_4BYTES`, no undo). When the
    row layer rolls back the insert of a SYS_INDEXES row, it calls
    `dict_drop_index_tree`, as `row_undo_ins_remove_clust_rec` does. This
    frees the tree and writes `PAGE_NO = FIL_NULL`, the root free and the
    write in one mini-transaction. `create_index_tree` likewise creates
    the tree and writes its `PAGE_NO` in one, as `dict_create_index_tree_step`
    does.
  - `DictTrx`: `EngineDictTrx` (`ad.dict_trx(trx)` / `ad.new_dict_trx()`)
    wraps a real `Trx`. It sets `trx->dict_operation` / `table_id`, which go
    into the undo log headers, also of a log that is older than the DDL.
    Recovery rolls marked transactions back before it loads the dictionary,
    and loads the table of each undo record by its id (`RecoveryUndoer`); if
    that fails, the start fails. Commit is `trx_commit`; rollback is
    `trx_general_rollback` with `RowEnv::undoer`. The writer finds the
    transaction by the id it had when the wrapper was made. After a commit
    inside a DDL operation, the row layer restarts it at the next row
    operation.
  - `register_sys_tables` registers the `SYS_*` tables with the row
    environment. Call it before recovered transactions are rolled back.
  - `DictFil` / `DdlFil`: `.ibd` files through `Fil`
    (`create_new_single_table_space`, `delete_tablespace`,
    `rename_tablespace`, `open_single_table_tablespace`). The names of the
    files follow those of the tables after the commit
    (`DictLoader::restore_file_names`). Each operation has its
    `MLOG_FILE_CREATE(2)` / `DELETE` / `RENAME` record in a mini-transaction of
    its own, as `fil_op_write_log` writes them. A new space is announced to
    the buffer pool and gets its header (`fsp_header_init`); a deleted one is
    marked with `Fil::start_delete` (`space->is_being_deleted`) and discarded
    from the pool (`buf_LRU_invalidate_tablespace`) before its file goes. The
    mark makes page reads fail with `DB_TABLESPACE_DELETED`: a reader must not
    load a page again whose unwritten changes were just discarded.
    `Fil::load_single_table_tablespaces` registers the `.ibd` files of the
    data directory at startup.
  - Two harness tests check the adapters against the C library on one set of
    files (`c_oracle_dict_ddl`). In the first, the C engine creates the
    database. This engine then runs CREATE TABLE / INDEX, RENAME, TRUNCATE
    and DROP through `DictDdl` over the adapters, inserts rows and shuts
    down. The C engine then lists, describes and reads our tables, inserts
    into them and runs DDL of its own on them. Finally this engine loads the
    C engine's DDL. In the second, this engine crashes during CREATE TABLE.
    The C engine recovers and rolls the DDL back, as it does its own; like
    1.0.6, it leaves the `.ibd` file behind (`#ddl-<space id>.ibd`).

1.0.6 has no table auto-increment counter in the dictionary. `dict_table_t`
has no autoinc field, and the embedded API has no autoinc calls.

## Target design

This is the original design. It is built, as described above, except that the drop of
a table in use is not refused: its name is free at the commit, and its trees or its
file go after its last handle is closed.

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
