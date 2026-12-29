# fsp: space management

See [Tablespaces, pages, extents and segments](../concepts/tablespaces.md) for
concepts and [FSP header, extent descriptors and inodes](../on-disk/fsp.md) for
bytes.

## Layout of the module

- `fsp0fsp.rs`: typed views over page bytes (`FspHeader`, `Xdes`, `Inode`,
  `InodePage`, `FsegHeader`; reads are `pub`, raw setters `pub(crate)`) with the
  structs that give the offsets (`SpaceHeader`, `ExtentDescr`, `SegInode`), and the
  1.0.6 algorithms, one Rust function per C function of the same name:
  `fsp_header_init`, `fsp_fill_free_list`, `fsp_try_extend_data_file`,
  `fsp_alloc_free_extent`, `fsp_alloc_free_page`, `fsp_free_page`,
  `fsp_free_extent`, `fseg_create(_general)`, `fseg_alloc_free_page(_general)`
  (the seven-case hint/direction strategy), `fseg_free_page`,
  `fseg_free_step(_not_header)`, `fsp_reserve_free_extents`,
  `fsp_get_available_space_in_free_extents`, and `fsp_validate`.
- `fsp0io.rs`: the `FspIo` trait (page get/create, file size and extension,
  in-memory extent reservations, system tablespace auto-extend settings) and
  `MemSpaces`, an in-memory implementation used by the tests and to build
  tablespace images.
- `fsp0ahead.rs`: the dry run of an operation ([below](#a-dry-run-before-each-change)).
- `fsp0sys.rs`: empty index trees on segments: the insert buffer tree that
  `fsp_header_init` creates for space 0, and `btr_create` for the dictionary
  roots.
- `fut/fut0lst.rs`: the on-disk lists (`flst_add_last`, `flst_remove`, ...)
  on any `FilePages` (`fut/fut0fut.rs`).

Every algorithm takes `io: &mut impl FspIo` and touches one page at a time
through `io.try_page(space, no)` / `io.try_page_mut(space, no)`, so the sequence of
writes is the 1.0.6 sequence and the bytes are the 1.0.6 bytes.

## A dry run before each change

The functions of `fut` and `fsp` are plain functions that never wait. If something
is missing, for example a page or its latch, they return a `Stop` that says what
it is. The caller waits for that and calls them again. So a function may only stop
before its first change.

An allocation finds out page by page what it needs, while it is changing these
pages already. Therefore each operation that changes several pages runs twice (`ahead!`). The first
run works on copies of the pages (`Ahead`) and can stop at any time. On its way it latches
every page that it comes to, creates the new ones, and has the file made longer if
that is necessary. Then the copies are thrown away, and the same code runs on the pages
themselves. It takes the same way, because the header page of the tablespace is latched
the whole time, and so it finds everything there.

Several operations can share one `Ahead`, if they are to be one change: an undo page
and a split, for example. What it latches is mostly the header page and one inode page,
so the copies cost little.

A dry run has one more advantage. If a list of the tablespace is damaged, it is mostly
noticed there. Nothing has changed then, and the engine can go on.

## Writes and redo

Every write goes through `FilePages` on the mini-transaction, which `Mtr`
implements: the view setters write through `PageWrite`, and `MtrPage` logs
each one with the record 1.0.6 writes (`MLOG_1BYTE`..`MLOG_8BYTES`,
`MLOG_WRITE_STRING`, `MLOG_INIT_FILE_PAGE`). The redo self-check verifies at
every commit that the records reproduce the page.

## Growing a file before the change

1.0.6 makes the file of a tablespace longer while it changes the header page and
the pages of the tree. Here the dry run works out by how much the reservation is
going to extend the file, and stops with `Stop::Grow` if the file is shorter. The
caller makes the file longer and tries again. The second run then finds the pages in
the file and only changes the header, in the same steps and with the same log records
as in 1.0.6.

`Fil` therefore knows two sizes. `space_get_size` is the length of the file, and
`space_size_in_use` leaves out the pages that were added ahead. If the file
can't grow, the operation remembers it (`Waits::cannot_grow`), and its next try does
without: it uses the last free pages, or fails with `OutOfFileSpace`.

The size is a guess, because others can take the extents first. Then the next dry run
notices it and stops with `Stop::Grow` again. Callers that are still async wait for the
file with their latches held. Tests count that (`n_grown_late`).

The functions of `fut0lst.rs` need no dry run. They latch the few pages they need
before they change one.

## Not ported yet

- `btr_search_drop_page_hash_when_freed` (no adaptive hash index).
- `log_fsp_current_free_limit_set_and_checkpoint`: `log0log.rs` has the
  function, but `fsp` doesn't call it when the free limit moves.

## 1.0.6 behaviour worth knowing

- `fseg_fill_free_list` is only called right after an extent was put on the
  segment's free list, so its "free list is empty" check always returns
  early: a segment never holds more than one free extent ahead.
- A segment takes a new extent (case 3) as soon as fewer than 1/8 of its
  reserved pages are free, even if its current extent is not full.
- Freeing a page of a free extent, or a page already marked free in a
  fragment extent, is tolerated (logged, no change).

## The system tablespace of a new database

`fsp0sys::create_system_tablespace` lays out a new `ibdata1` like 1.0.6 does:

1. the FSP header and the insert buffer tree (pages 0..4);
2. the trx sys header, with the first rollback segment (`trx0sys`, `trx0rseg`; pages 5 and 6);
3. the dictionary header and the empty roots of the SYS_* indexes (`dict0boot`; pages 7..12);
4. the doublewrite buffer (pages 13..44 and 64..191).

`TrxSysHeader`, `DoublewriteHeader`, `RsegHeader` and `DictHeader` are the typed views for these pages.

The `c-oracle` test `harness/tests/c_oracle_system_space.rs` compares the result with a database created by the C library. Apart from checksums and LSNs, every page is byte-identical except the ones listed in ON_DISK.md section 7 ("System tablespace of a new database"): the system table records, the undo log, the stored trx id and the doublewrite copies.
