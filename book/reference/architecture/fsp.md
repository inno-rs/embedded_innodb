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
- `fsp0sys.rs`: empty index trees on segments: the insert buffer tree that
  `fsp_header_init` creates for space 0, and `btr_create` for the dictionary
  roots.
- `fut/fut0lst.rs`: the on-disk lists (`flst_add_last`, `flst_remove`, ...)
  on any `FilePages` (`fut/fut0fut.rs`).

Every algorithm takes `io: &mut impl FspIo` and touches one page at a time
through `io.page(space, no)` / `io.page_mut(space, no)`, so the sequence of
writes is the 1.0.6 sequence and the bytes are the 1.0.6 bytes.

## Writes and redo

Every write goes through `FilePages` on the mini-transaction, which `Mtr`
implements: the view setters write through `PageWrite`, and `MtrPage` logs
each one with the record 1.0.6 writes (`MLOG_1BYTE`..`MLOG_8BYTES`,
`MLOG_WRITE_STRING`, `MLOG_INIT_FILE_PAGE`). The redo self-check verifies at
every commit that the records reproduce the page.

## Not ported yet

- `ibuf_free_excess_pages` before allocations in space 0 (no insert buffer).
- `btr_search_drop_page_hash_when_freed` (no adaptive hash index).
- `log_fsp_current_free_limit_set_and_checkpoint` (redo owner).
- Compressed tablespaces (`zip_size != 0`) are rejected.
- The B-tree layer still allocates with the legacy `Fsp` bump allocator; it
  moves to `fseg_alloc_free_page_general` once `btr_create` makes segments.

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
