# The data dictionary

The chapter [Changing tables](../ddl.html) explains how a table is changed while others use
it. This page is about where its description is stored.

The **data dictionary** is InnoDB's catalog of tables, columns and indexes. It is
stored in InnoDB itself, in ordinary clustered indexes in the system tablespace,
and cached in memory.

## System tables

There are four system tables:

| Table | Key | Contents |
|---|---|---|
| `SYS_TABLES` | `NAME` | table name, id, number of columns (with the compact flag in its high bit), type/flags, space id |
| `SYS_COLUMNS` | `(TABLE_ID, POS)` | column name, main type, precise type, length, precision |
| `SYS_INDEXES` | `(TABLE_ID, ID)` | index name, number of fields, type (clustered/unique), space, root page number |
| `SYS_FIELDS` | `(INDEX_ID, POS)` | column name for each index field (and prefix length) |

Two more, `SYS_FOREIGN` and `SYS_FOREIGN_COLS`, hold foreign keys. No call of the API creates
one, but the engine obeys those that it finds ([Foreign keys](../foreign-keys.html)).

There is also a secondary index `ID_IND` on `SYS_TABLES(ID)` so tables can be found
by id. The root page numbers of these system indexes are fixed and recorded in the
**dictionary header** page in the system tablespace, along with the counters for
the next row id, table id, index id and space id.

## Bootstrapping

On first start the engine creates the dictionary header and the system table
B+trees ("dict create"). On every subsequent start it reads the header, builds the
in-memory definitions of the system tables from hard-coded knowledge, and then
loads user tables lazily on first use by reading `SYS_TABLES`, `SYS_COLUMNS`,
`SYS_INDEXES` and `SYS_FIELDS`.

## DDL is transactional data

Creating a table is a sequence of row inserts into the system tables plus the
creation of index trees, all done inside a transaction. That is why Embedded
InnoDB requires a *schema lock* (`ib_schema_lock_exclusive`) and a transaction for
`ib_table_create`, and why a crash mid-DDL is cleaned up by normal rollback.

Only one transaction at a time can have such changes that aren't committed. The
next one waits when it takes the schema lock, also if the first one has given the
lock back (`ib_schema_unlock`), and gets `DB_LOCK_WAIT_TIMEOUT` after
`lock_wait_timeout` seconds. In 1.0.6 it would go on, and both could then wait for
each other.

A tree can't come back once its pages are free. So `ib_index_drop` only moves the
row of the index in `SYS_INDEXES` to table id 0, which no table has. The tree is
freed after the commit, when no cursor is open on the table any more, or at the
next start. Then the row is deleted.

## The in-memory cache

The in-memory cache (`dict_sys`) maps table names and ids to table objects, which
hold column definitions and index objects (with field lists, `n_uniq`, root page
and so on). Row operations, the B+tree layer and the record layer all consume
these objects to interpret records.
