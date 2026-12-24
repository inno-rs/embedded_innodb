# Layers and module map

The crate mirrors InnoDB's layering. Each layer may depend only on layers below
it. The rewrite proceeds **bottom-up**: a layer is rebuilt only once everything it
depends on is trustworthy.

```text
 +-----------------------------------------------------------------+
 |  api      ib_* Rust API  +  extern "C" ABI  +  generated innodb.h |   planned
 +-----------------------------------------------------------------+
 |  row      insert / update / delete / select on tuples           |   stub
 |  que      query graph threads (minimal)                         |   types only
 +--------------------+--------------------+-----------------------+
 |  trx  (+ undo,     |  lock              |  dict                 |
 |  read views,       |  table/record      |  in-memory cache +    |
 |  rollback segment) |  locks, deadlock   |  SYS_* persistence    |
 |  partial           |  partial, in-mem   |  cache only           |
 +--------------------+--------------------+-----------------------+
 |  btr      B+tree, cursor, persistent cursor                     |   rewrite
 |  page     index page directory, page cursor                     |   keep layout
 |  rem      physical records, comparison                          |   keep
 +-----------------------------------------------------------------+
 |  fsp      space header, extents, segments    fut  file lists    |   keep layouts,
 |                                                                 |   rewrite alloc
 +-----------------------------------------------------------------+
 |  mtr      mini-transactions, memo, redo record encoding         |   rewrite
 |  log      redo log buffer, files, checkpoints                   |   rewrite
 +-----------------------------------------------------------------+
 |  buf      buffer pool, LRU, flush list, doublewrite, page guards |   rewrite
 +-----------------------------------------------------------------+
 |  fil      tablespaces and file nodes                            |   rewrite
 |  os       file primitives, I/O submission                       |   rewrite
 +-----------------------------------------------------------------+
 |  data  typed tuples | mach  big-endian codec | ut  utilities     |   keep
 |  sync  latches      | srv   config / startup | innodb  types     |
 +-----------------------------------------------------------------+
```

## Dependency rules

- Lower layers never import from higher ones. In particular `buf` does not know
  about B+trees, and `mtr` does not know about records.
- Page *contents* are interpreted only through typed views (`page`, `rem`, `fsp`,
  `fut`, `trx::undo`) that sit on top of a page guard handed out by `buf`.
- All multi-byte on-disk integers go through `mach` (big-endian).
- Engine-wide singletons in the C code (`buf_pool`, `log_sys`, `fil_system`,
  `trx_sys`, `lock_sys`, `dict_sys`) become fields of an engine context object that
  is passed explicitly, so that tests can run many independent engines in
  parallel.

## Chapters

- [Module naming convention](naming.md)
- [Leaf layers](leaf.md) — `mach`, `ut`, `fut`, `data`, `rem`
- [os and fil](os-fil.md)
- [buf](buf.md) — including the page-guard design
- [mtr and log](mtr-log.md) — including the commit protocol
- [fsp](fsp.md)
- [page and btr](btr.md)
- [dict](dict.md)
- [row, trx, lock](row-trx-lock.md)
- [srv and recovery](srv.md)
