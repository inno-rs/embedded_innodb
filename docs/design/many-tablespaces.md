# Many tablespaces

Step 4 of [#486](https://github.com/inno-rs/inno-rs/issues/486). This is a
design. Nothing of it is implemented yet. It should be enough to build steps 5 and 6.

**The proposal:** in a new kind of database, the file of a tablespace is named after its
space id, not after its table. The engine then computes the path from the id. It needs no
directory, no scan at the start and no names in the log, and a rename touches no file.

Statements about the code are those of commit `20f54fb`. What was not checked is listed
[at the end](#what-was-not-checked).

## The decisions

| Question | Decision |
|---|---|
| Is a new B-tree from the space id to the file needed? | No. Neither is an index on `SYS_TABLES`. The path is computed |
| How does the engine find a file? | `#tablespaces/<shard>/<space id>.ibd`. The flags are on page 0, the size is that of the file |
| What keeps DDL and files in step? | One row of `SYS_INDEXES`, that of the clustered index. It exists before the file and longer than the file |
| Who gets it? | Databases created with `tablespace_files = by_id`. The default stays `by_name`, which 1.0.6 can read |
| How do old versions refuse it? | By file format number 4 in the system tablespace |
| What is in memory? | Objects of tablespaces that are referenced or have an open file. No new limit is needed |
| How does recovery know the files? | Every log record has a space id. No new records, and nothing extra at a checkpoint |
| What does a normal start check? | Nothing for each table |
| Many tables in one tablespace? | This works today in the system tablespace. General tablespaces are not built for now |

## What happens today

Every start does work for each tablespace and each table, also after a clean shutdown.
I tried 1,500 empty tables with an unoptimised build:

- With a limit of 1,024 open files for the process, **the start fails** (`DB_ERROR`).
- A clean start calls `fsync` 3,008 times. With one table it is 10 times.
- The start after a crash, right after the tables were created, calls it 66,053 times.

| Part | What it does for each tablespace or table |
|---|---|
| Recovery, `FilePageStore::open_dir` (`src/log/log0store.rs`) | Opens each `.ibd` file, reads page 0, and **keeps all files open** until recovery ends. This happens before it is known whether there is anything to recover |
| Recovery, `FilePageStore::flush` | Syncs **every** file. `DblwrArea::write_pages` does this twice for each batch of 128 pages, so the cost is the number of files times the number of batches |
| Start, `find_single_table_spaces` (`src/srv/srv0engine.rs`) | Opens and reads each file again |
| Start, `space_added` of the pool | Reserves 1 MB of addresses in `VmPool`, or the first entries in the array pool. Not needed for reading: `prepare` in both pools does it on demand |
| Start, `load_dictionary` (`src/srv/srv0dict.rs`) | Reads all rows of `SYS_TABLES` twice, then loads **every table** into the dictionary cache and the row layer |
| Start, `drop_all_temp_indexes` and `drop_all_temp_tables` | Read all rows of `SYS_INDEXES` and `SYS_TABLES` into memory |
| `Fil::try_to_close_file_in_lru` | Visits all tablespaces to close one file |
| `Fil::flush_file_spaces` | Visits all tablespaces at each checkpoint, at a shutdown, and when no file can be closed |
| Rollback of DDL, `DictSys::copy_without` | Copies the maps of the whole dictionary cache |
| `VmPool` | The region of a space (256 bytes) is never freed. DROP gives its addresses back, but nothing else does |

These parts depend only on what is used:

- **The insert buffer** has one tree for all tablespaces, and counts merges only for those
  that have some running. But it treats a tablespace that `Fil` doesn't have as dropped,
  and **deletes its entries** (`Ibuf::read_merge_pages`). This matters below.
- **Purge and rollback** have no work for each table. But they take a table that isn't in
  the dictionary cache for a dropped one, and skip its records (`RowPurger`,
  `RowUndoer::table_of`). That is why the start loads all tables.
- **The doublewrite buffer** has 128 pages, so a start looks at no more than 128
  tablespaces for it.
- **Statistics** don't exist in this engine.

## Why there is no directory

| | Verdict |
|---|---|
| **File names from the space id** | **Recommended** |
| A new B-tree from the space id to name and flags | Works, but has the problems below |
| An index on `SYS_TABLES` by the space id | The same problems. It also needs a new root in the dictionary header |
| `SYS_TABLES` as it is | Leads only from a name to a space id. The other way needs a scan |
| All names in memory, as today | Needs the scan, and memory for each tablespace |
| A file of its own with all names | A second log, with its own recovery |

A directory in a B-tree has three problems:

1. **It is read through the buffer pool.** To write a dirty page, the flusher needs the
   file, so it may have to read a directory page, which needs a free frame, which needs the
   flusher. The same happens while a page is read. The issue says that the system
   tablespace breaks this circle. That is true for files, but not for frames. The pages of
   the directory, or a reserve of frames, would have to stay in memory.
2. **A name can't change together with its file.** A mini-transaction and a rename in the
   file system are two steps. The directory would need the old and the new name for a
   while, and whoever loads a tablespace would have to try both.
3. **A row of `SYS_TABLES` changes before the commit,** and the file after it
   ([transactional-ddl.md](transactional-ddl.md)). So the row names the wrong file in
   between, and after a crash.

With computed names, loading a tablespace needs only the file system.

**What is lost:** a person can't see in the directory listing which file belongs to which
table. `Engine` therefore gets a function that returns the path of a table. If readable
names matter more, the directory is the next best choice. It would have one row for each
space id with the flags and up to two names. The row is written before the file is touched,
and the second name is removed after the file has been renamed or deleted.

## The files

`<data home>/#tablespaces/<space id / 4096>/<space id>.ibd`, both numbers in hexadecimal
with leading zeros, such as `#tablespaces/00001/000010a3.ibd`. So a directory has at most
4,096 files. It is made when it is first needed and is never removed.

The contents of the files don't change. Loading a tablespace opens its file, asks for the
size, and reads the first 1,024 bytes. These have the space id, which must be the one in
the name, and the flags. Both never change, so a torn page 0 has them too.

The directories of the databases stay, empty, because `database_create` makes them, and
CREATE and RENAME fail without them today. Both will check for them explicitly. The
database name `#tablespaces` is refused.

### The marks in the system tablespace

- **File format number 4.** It is on the trx sys page, like number 2 of the
  [prefix format](page-format.md#the-format-flags) and number 3 of the
  [truncated format](prefix-compression.md#the-format-number). As there, a build refuses a number that
  it doesn't know, before recovery and before it changes any file.
- **The layout**, 4 bytes in front of the number, at offset 16364 of the same page: 0 for
  `by_name`, 1 for `by_id`, 2 for a conversion that isn't finished. The number alone isn't
  enough, because a later format may have number 5 and either layout. The field counts only
  from number 4 on. Whoever raises the number to 4 or more writes the field too.
- **The highest space id**, 4 bytes at offset 24 of the dictionary header, where MySQL
  5.7 has it (`DICT_HDR_MAX_SPACE_ID`). These bytes are always 0 today. The id is written
  when it is given out, like a table id. It replaces the search in all files, in
  `SYS_TABLES` and in the insert buffer.

A new database gets the marks in the mini-transaction that creates the system tablespace.
The first checkpoint makes them durable before any table exists.

**Older versions:**

- **1.0.6** refuses number 4 before recovery. But its shutdown after the refusal can
  damage the log, as [page-format.md](page-format.md#the-format-flags) describes.
- **Builds of this engine that check before recovery** refuse and change nothing.
- **Older builds of this engine** check after recovery. After a crash they apply the log
  to the system tablespace. They skip all other pages, because they don't look two
  directories deep. They leave the checkpoint where it is, so the right build can still
  recover.

## From a space id to a file

Today many callers ask `Fil::space_get_by_id` and read `None` as "dropped". With tablespaces
that are loaded on demand, `None` can also mean "not loaded". Mixing them up **loses
committed rows** in the insert buffer. So there are two functions:

| Function | Result |
|---|---|
| `Fil::acquire(id).await` | A reference, after loading if necessary. `TablespaceDeleted` if there is no such file, and **another error for any other failure**, such as too many open files |
| `Fil::loaded(id)` | The object, for code that can't wait. The caller must know that somebody holds a reference. In tests, a missing one is a panic |

A missing file counts as dropped only if its shard directory exists. If `#tablespaces` is
missing, the start is refused. Otherwise a disk that isn't mounted would look like a
million dropped tables.

**The rule:** whoever works on a page of a tablespace holds a reference, or relies on
somebody who does.

| Who | Reference |
|---|---|
| Statements, purge and rollback | The table definition (`DictTable`) holds one from loading to its end. So the usual path costs nothing new |
| The flusher | Takes one for each tablespace of a batch, before the batch takes a block of the doublewrite buffer |
| Reading a page | The task that reads holds its own, because it can outlive its caller. So does the merge that follows |
| Background merges of the insert buffer | Take one before they read the page |
| Removing a dropped table or index | Takes one for the space in the row |
| Recovery | Takes one for each tablespace that the log or the doublewrite buffer names |

`Fil::read`, `write` and `flush` still take an id and call `acquire` themselves. These
places read `None` as "dropped", or as "not compressed", and have to change:

- `Ibuf::read_merge_pages`, `pending_merges_inc`, `delete_rec_pessimistic`,
  `Ibuf::space_zip_size` and `IbufReadHook::wants`;
- `locate_or_grow` in `vm.rs`, `prepare` in `array.rs`, and `zip_size_of` and `space_size`
  in `backend.rs`;
- `FilStore` in `src/buf/pool/store.rs`;
- `space_size` in `src/fsp/fsp0io.rs`;
- `delete_space`, `space_for_table_exists` and `recreate_tablespace` in `dict0adapt.rs`.
  Here a wrong "dropped" leaves a file behind.

## The objects in memory

An object stays while it has a reference, an open file, a write that isn't synced, or a
failed sync. Otherwise it goes. The number of objects is therefore bounded by the cached
tables (step 3 of #486) and `open_files`. A limit of its own would add nothing: reading
from a closed file costs an `open` in any case, and loading costs one small read more.

The system tablespace always stays. In a `by_name` database all objects stay, as today,
because nothing else knows their names.

### States

`Fil` has a map from the id to one of these. An id that isn't in the map is not loaded.

| State | Who finds it |
|---|---|
| Loading | Waits for the same load. If the loading task is dropped, one of those who wait starts again |
| Ready | Gets a reference |
| Deleting | Gets `TablespaceDeleted` at once |

- **Loading** opens the file without a lock, and then puts the object into the map under
  the lock. An error goes to all who wait, and the entry is removed, so the next call tries
  again.
- **Evicting** happens under the lock of the map, when the last reference goes or the file
  is closed. References are only given out under the same lock, so nobody can get one
  meanwhile. The file handle is closed after the lock is released. A load that comes right
  after that opens the file again. This is safe, since everything was synced.
- **Deleting** sets the state first. Then it goes on as `delete_space` today: it waits for
  merges, deletes the entries in the insert buffer, and drops the pages from the pool. Then
  it waits for running I/O with the lock `FilSpace::io`, deletes the file, and syncs the
  directory. Old references stay valid as memory, but each I/O through them returns
  `TablespaceDeleted`. If the file can't be deleted, the state stays, and the removal is
  tried again as in transactional-ddl.md.
- **Deleting while somebody loads** waits for the load first.

### Order of the latches

Page latches, index latches and the dictionary latch come first, then `FilSpace::io`, then
the map, then the files of one tablespace. The last two are never held across an `await`.
A load can be awaited under a page latch: it does nothing but file I/O, and at the
`open_files` limit it may sync and close other files. It never waits for a latch, a frame or
the log.

The lists of step 1 of #486 (open files in the order of use, files with unsynced writes)
belong under the lock of the map, because closing and evicting are decided together.

### The virtual memory pool

`space_added` at the start goes away, for both layouts. A used tablespace keeps its region
and at least 1 MB of addresses until it is dropped. The default reserve of 16 TB is enough
for 16 million small ones. By calculation, each one also keeps about 3 KB of memory, most
of it for page tables, which would be 3 GB for a million used ones.

If the measurement confirms this, the addresses can be given back when the object goes and
no page of the space is in the pool. Nobody has a reference then, which is just what
`release_space` demands. It needs a counter of the resident pages for each space, and a
load has to wait until it is done. This is an extra step, not part of the first version.

## CREATE, DROP, RENAME and TRUNCATE

A `by_id` database needs transactional DDL (steps 5 to 12 of
[transactional-ddl.md](transactional-ddl.md)). The one addition is this rule:

**A file exists only while a row of a clustered index in `SYS_INDEXES` names its space.**
The row is durable before the file is made, and it is removed after the file is gone for
good. So no crash leaves a file that nobody knows, and the start doesn't have to look.

`SYS_TABLES` is not the right place for this rule. A rename deletes a row there and inserts
another one with the same space, so undoing the insert would delete the file of a living
table.

| Statement | In a `by_id` database |
|---|---|
| CREATE | 1. The rows of the table and its columns, with a new space id. 2. The row of the clustered index. 3. **Flush the log.** 4. Make the file, and sync it and its directory. 5. The tree and `PAGE_NO`, then the other indexes. 6. Commit. There is no temporary name and no rename |
| DROP | As there: the row moves to table id 0. After the commit the file is deleted, **the directory is synced**, and then the row is deleted |
| TRUNCATE | A CREATE and a DROP with new ids, as there |
| RENAME | Only rows change |
| CREATE and DROP INDEX | No difference |

**Undoing** the insert of a clustered index with `SPACE` other than 0 deletes the file and
syncs the directory, and only then removes the row. This is where `undo_insert_rec`
frees a tree today. It is the same after an error, a rollback to a savepoint, a full
rollback and a crash. Rows with table id 0 are the exception, as for trees.

- A missing file counts as deleted. A crash can come before the file is made or after it
  is deleted.
- Deleting must not need page 0. After a power failure it can be empty.
- If deleting fails during a rollback, the file stays and an error is logged. This is the
  only way to an orphan. A check on request (`tablespace_check`) compares the files with
  `SYS_INDEXES`, and the tests call it after each scenario.

Today the file is made in `create_table_low`, before any row. In a `by_id` database this
moves to the creation of the clustered index.

**Without a redo log** the order is the same and the flushes do nothing. As today, such a
database promises nothing after a crash.

## Recovery

Recovery doesn't need to be told which files have changed. Each log record has a space id,
and that gives the path.

1. The doublewrite buffer is read. For each copy, the tablespace is loaded.
2. The log is read. All records are kept, without asking whether the tablespace exists.
   Memory is limited by the batches, as today.
3. When a batch is applied, each tablespace is loaded when its first page comes. If there
   is no file, its records are skipped. If the log has no `MLOG_FILE_DELETE` for it, a
   warning is logged, because the file may be lost.
4. **Every file with a record after the checkpoint is synced**, also if recovery wrote
   nothing to it. The killed process may have written the page without a sync, and the next
   checkpoint would forget its log (scenario E15 of [log.md](simulation/log.md)). For this,
   recovery marks each tablespace that it loads as not synced.

Recovery uses the same `Fil` as the engine after it, through `FilStore`, so `open_files`
holds here too. This replaces `FilePageStore`, which also reads compressed tablespaces at
the wrong place (E12).

- **Renamed later:** the path is the same.
- **Deleted later:** there is no file, and the records don't matter.
- **Made shortly before the crash:** the file and its directory were synced before the
  first record about its pages.

**The way of MySQL 5.7** is to write the name of a tablespace into the log (`MLOG_FILE_NAME`)
when it is changed for the first time since the last checkpoint. At each checkpoint it
writes the names of all of them again, under the mutex of the log
(`fil_names_clear`). Recovery needs the last names before it applies anything, so it may
read the log twice. Here this would add a check to each mini-transaction and about 40
bytes for each changed tablespace to each checkpoint, also when nobody crashes. It also
needs rules for a name that changes in between. A computed path needs none of this.

## A normal start

In a `by_id` database:

1. The number and the layout on the trx sys page, and that `#tablespaces` exists.
2. The files of the system tablespace and the log.
3. Recovery, if there is something in the log.
4. The highest space id, from the dictionary header.
5. The rollback of open transactions, which loads their tables by id.
6. The pending rows, with one lookup for table id 0.

`load_dictionary`, the search for `.ibd` files and the search for temporary indexes and
tables are left out. Purge and rollback must be able to load a table by its id for this.
They may skip a record only if `SYS_TABLES` has no such id. An error while loading must not
count as "dropped". Step 3 of #486 needs the same.

**A missing file** is noticed when its table is opened. The table then behaves as today
(`ibd_file_missing`).

## Databases that exist already

They stay as they are. The layout is chosen when a database is created, like the setting
says, and never changes. Whoever wants the new layout can copy the
tables.

**A conversion in place** is possible later, as an offline function after a clean shutdown:

1. Write number 4 and layout 2, and the highest space id, and make a checkpoint.
2. Rename the file of each table to its new name. Then sync the directories.
3. Write layout 1, and make a checkpoint.

With layout 2, a normal start is refused. The conversion can be started again: it takes each
file where it finds it. It refuses to begin with pending rows or open transactions.
There is no way back to `by_name`.

**What `by_name` databases gain:** steps 1 to 4 [below](#the-steps) help them too. They
still need one scan at the start, because only page 0 connects a file with its id. But it
keeps no file open and syncs nothing that wasn't touched.

## Many tables in one tablespace

This is the open question of the issue.

**It works today** with `file_per_table` turned off. All tables are then in the system
tablespace, and there are no `.ibd` files to open. With 1,500 empty tables, `ibdata1` had
40 MB. Files of their own would be 94 MB, at 64 KB each. The limits:

- Only `REDUNDANT` and `COMPACT` tables. `create_table_low` removes the other formats.
- The system tablespace never gets smaller. The space of a dropped table is used again.
- DROP frees the trees page by page, instead of deleting a file.
- All tables share the latches for the allocation of pages. This can slow down many
  writers. It wasn't measured.
- The start still loads all table definitions. Step 3 below solves that for both.

**General tablespaces**, several shared ones with names, would also need:

- a system table with their names, ids and flags, and statements to create and drop them;
- a choice of the tablespace in the table schema;
- a mark "shared" for a tablespace. Today, a space other than 0 means "a file of its own" in
  `drop_table`, `truncate_table`, `rename_table`, `space_for_table_exists`, and in the meaning
  of pending rows;
- another file format number, because 1.0.6 would delete the shared file with the first
  table.

**Recommendation:** don't build them now. If the tables are small and none has to be moved
or restored by itself, use the system tablespace. If they need files of their own, use
`by_id`. General tablespaces fit on top of `by_id` later, since their files are found in the
same way.

## Settings

| Setting | Values | Meaning |
|---|---|---|
| `tablespace_files` | `by_name` (default), `by_id` | The layout of a **new** database. For an existing one it is ignored, with a message if it differs. It can't be changed after the startup. `INNODB_TABLESPACE_FILES` overrides it, so that all tests can run with both |
| `open_files` | as today | Now also limits recovery and the unused objects |

The limit of the dictionary cache is a matter of step 3 of #486.

## Tests

**Counting work.** The counters of step 2 of #486 are extended to the start: opened files,
syncs, and rows read from the system tables, with 10 and with 1,000 tables. In a `by_id`
database they must be equal. A start with fewer allowed files than tables must succeed.

**Small limits.** The tests of the engine, the insert buffer and the simulation also run
with `open_files` at its minimum and a small dictionary cache. A path without a reference
then ends in the panic of `loaded`.

**Power failures** (`test0sim_engine`), with `tablespace_files = by_id` in part of the
seeds, with names that are lost when a directory isn't synced, and with these new moments:

| Moment | What must hold | Mistake to plant |
|---|---|---|
| Between the row and the file of a CREATE | The table is gone, and there is no file | Make the file before the log is flushed |
| After the first page writes into a new file | Its pages are recovered | Don't sync the directory |
| Between deleting a file and its row, in a DROP and in a rollback | The next start finishes it | Remove the row first; don't sync the directory in between |
| After a rename that isn't committed | The table has its file | Delete the file when a row of `SYS_TABLES` is undone |
| After the checkpoint that follows the recovery of a killed process | No row is lost | Sync only the files that recovery wrote |
| During recovery, more changed tablespaces than `open_files` | All rows are there | Close a file without a sync |

**I/O errors.** An `open` that fails for another reason than a missing file must not lose
entries of the insert buffer, undo records or the file of a DROP. The mistake to plant is
to report `TablespaceDeleted`. The same goes for a missing shard directory.

**Shuttle**, in `src/fil`. The mutexes there have to come from `ut0sync` first, because
Shuttle doesn't see those of `std`.

| Model | Mistake to plant |
|---|---|
| Two tasks load the same tablespace, one of them is dropped | Leave the entry in "Loading" |
| The last reference goes while another task asks for one | Check the count without the lock |
| A page is written and synced while the file is closed and the object evicted | Evict with an unsynced write |
| A load meets a deletion | Put the object into the map without looking at the state again |
| A deletion meets the flusher and a merge | Delete the file without waiting for I/O |
| A pool of a few frames, all dirty, whose tablespaces aren't loaded | None. It must not hang |

**Formats.** A build that knows only number 2 refuses the database and leaves all files as
they are, after a clean shutdown and after a crash. The 1.0.6 library refuses it too, as in
`c_oracle_file_format`.

## The steps

Each step can be merged alone. "Both" means that it helps `by_name` databases too.

| | Step | Waits for |
|---|---|---|
| 1 | **Recovery opens few files** (both). `FilePageStore` keeps paths instead of open files, opens them on demand within `open_files`, and syncs only files with a record after the checkpoint. The engine uses this scan instead of a second one. **This is a bug fix** for databases with more tables than allowed files, so it should come first | – |
| 2 | **"Dropped" and "failed" are different** (both). `Fil::acquire` and `Fil::loaded` with today's map, and all callers in the list above | – |
| 3 | **The start loads no tables** (both). Purge and rollback load them by id, and `load_dictionary` keeps only the check of the names and the highest id | step 3 of #486 |
| 4 | **No `space_added` at the start** (both) | – |
| 5 | **References.** Table definitions, the flusher, reads, merges and drops hold them. Nothing is evicted yet | 2 |
| 6 | **Loading and evicting in `Fil`,** with the three states and the Shuttle models. The path is a function that tests can set. The engine doesn't use it yet | 5, step 1 of #486 |
| 7 | **Recovery runs on `Fil`,** and `FilePageStore` goes away (both). This fixes E12 | 1, 2 |
| 8 | **The marks:** number, layout and highest space id. Only tests can create such a database, with the number 24 until step 11, so that no unfinished one stays readable | – |
| 9 | **DDL in `by_id` databases:** the order of CREATE, the file in the undo, `tablespace_check` | 6, 8, steps 5 to 12 of transactional-ddl.md |
| 10 | **Recovery and start without a scan** in `by_id` databases, with the moments for power failures | 3, 7, 9 |
| 11 | **The setting becomes public,** with number 4. `ON_DISK.md` describes the layout. After that come steps 7 and 8 of #486 | 10 |
| 12 | If the measurement asks for it: give back addresses in the pools | 11 |
| 13 | If somebody asks for it: the conversion | 11 |

Steps 1, 2, 4 and 8 don't depend on anything and can begin at once.

## Questions for the owner

1. **May the files have numbers instead of names?** *Recommendation: yes.* It removes the
   directory, the names in the log and the renames. The price is that the file names say
   nothing to a person.
2. **A million files, or a million tables?** *Recommendation:* do steps 1 to 4 in any case,
   since they help both. Steps 5 to 11 are only for files.
3. **May existing databases stay `by_name` without a conversion?** *Recommendation: yes*,
   until somebody needs one.

## What was not checked

- Nothing was measured with a million tablespaces. The memory of `VmPool` and the size of
  the log records are calculated.
- That builds from before the early check leave a `by_id` database usable after a crash
  follows from reading the code. The test for it is part of step 8.
- For MySQL 5.7 I read `fil_names_clear`, `recv_group_scan_log_recs` and the dictionary
  header, but ran nothing.
- Limits of file systems other than the one used here, for example on the number of files.
- Copying a database while it runs. No code for it exists here.
