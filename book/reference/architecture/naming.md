# Module naming convention

InnoDB source files are named `<module>0<component>.<ext>`: `buf0buf.c` is the
core of the buffer module, `buf0lru.c` its LRU, `btr0cur.c` the B+tree cursor,
`row0ins.c` row insertion, and so on. This crate keeps the same scheme so that a
reader can move between the C reference and the Rust code without a lookup table:

| C file | Rust module |
|---|---|
| `mtr/mtr0mtr.c`, `include/mtr0mtr.h` | `src/mtr/mtr0mtr.rs` |
| `fsp/fsp0fsp.c` | `src/fsp/fsp0fsp.rs` |
| `btr/btr0pcur.c` | `src/btr/btr0pcur.rs` |

The buffer pool is the exception. Its design is not that of 1.0.6, so the files in
`src/buf/pool` have names of their own, such as `lru.rs`, `flush.rs` and `dblwr.rs`.

Conventions used on the Rust side:

- `xxx0types.rs` holds the types and constants of module `xxx` (like
  `include/xxx0types.h`).
- Unit tests for `xxx0yyy.rs` live in `xxx0yyy_tests.rs` (some older files use
  `_test.rs`) next to it and are included as a `#[cfg(test)]` module.
- Each top-level directory under `src/` is one InnoDB module with a `mod.rs`.
- Function names may keep the InnoDB prefix where it aids cross-referencing
  (`page_cur_search_with_match`, `fseg_alloc_free_page_general`), but new code
  should prefer methods on types (`Mtr::page_mut`).
- `innodb/innodb0types.rs` holds engine-wide primitive types such as `Lsn`,
  `SpaceId`, `PageNo`, `PageId`, `TrxId` and `UNIV_PAGE_SIZE`.

Module prefixes you will meet:

| Prefix | Meaning |
|---|---|
| `api` | public API |
| `btr` | B+tree |
| `buf` | buffer pool |
| `data` | data tuples and types |
| `dict` | data dictionary |
| `fil` | tablespace / file layer |
| `fsp` | file space management |
| `fut` | file-based utilities (lists) |
| `ibuf` | insert buffer |
| `lock` | transactional locks |
| `log` | redo log |
| `mach` | machine-independent byte encoding |
| `mtr` | mini-transactions |
| `os` | operating-system interface |
| `page` | index pages |
| `que` | query graph |
| `read` | read views |
| `rem` | records |
| `row` | row operations |
| `srv` | server: config, startup, background threads |
| `trx` | transactions, undo, rollback segments |
| `ut` | utilities |
