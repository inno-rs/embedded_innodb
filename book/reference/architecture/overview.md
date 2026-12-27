# Layers and module map

The crate mirrors InnoDB's layering. Each layer is built on the ones below it.

```text
 +------------------------------------------------------------------+
 |  api      ib_* Rust API (C ABI and innodb.h: the crate capi)     |
 |  srv      config, startup, shutdown, background tasks            |
 +------------------------------------------------------------------+
 |  row      insert / update / delete / select on tuples            |
 +--------------------+--------------------+------------------------+
 |  trx   (+ undo,    |  lock              |  dict                  |
 |  rollback segment) |  table/record      |  in-memory cache +     |
 |  read  read views  |  locks, deadlock   |  SYS_* persistence     |
 +--------------------+--------------------+------------------------+
 |  ibuf     insert buffer                                          |
 |  btr      B+tree, cursor, persistent cursor                      |
 |  page     index page directory, page cursor, compressed pages    |
 |  rem      physical records, comparison, normalized keys          |
 +------------------------------------------------------------------+
 |  fsp      space header, extents, segments    fut  file lists     |
 +------------------------------------------------------------------+
 |  mtr      mini-transactions, memo, redo record encoding          |
 |  log      redo log buffer, files, checkpoints, recovery          |
 +------------------------------------------------------------------+
 |  buf      buffer pool, LRU, flush list, doublewrite, page guards |
 +------------------------------------------------------------------+
 |  fil      tablespaces and file nodes                             |
 |  os       file primitives, I/O submission                        |
 +------------------------------------------------------------------+
 |  data  typed tuples | mach    big-endian codec | ut  utilities   |
 |                     | innodb  types            |                 |
 +------------------------------------------------------------------+
```

`que` (query graphs) has only types, which nothing uses.

## Dependency rules

- A lower layer doesn't use the logic of a higher one. In particular `buf` does not
  know about B+trees. Where a lower layer has to call up, it does so through a
  trait: the insert buffer is reached through `IbufHooks`. Some imports do point
  upwards, for example for constants and header structs of `fsp` and `page`, or
  because `Mtr` implements the page access traits of `fsp` and `btr`.
- Page *contents* are interpreted only through typed views (`page`, `rem`, `fsp`,
  `fut`, `trx::undo`) that sit on top of a page guard handed out by `buf`.
- All multi-byte on-disk integers are big-endian. They go through `mach` or the
  header structs (see the [coding guidelines](../contributing/guidelines.md#header-fields)).
- Engine-wide singletons in the C code (`buf_pool`, `log_sys`, `fil_system`,
  `trx_sys`, `lock_sys`, `dict_sys`) are fields of an engine context object that
  is passed explicitly, so that tests can run many independent engines in
  parallel.

## The pages of this part

They all describe the code of today. Only the last one is history.

- [Module naming convention](naming.md)
- [Leaf layers](leaf.md) — `mach`, `ut`, `fut`, `data`, `rem`
- [os and fil](os-fil.md)
- [buf](buf.md) — how the engine uses the pool
- [the three pools](buf-design.md) — what is inside of it, and how to add one
- [mtr and log](mtr-log.md)
- [fsp](fsp.md)
- [page and btr](btr.md)
- [Normalised keys](normalized-keys.md)
- [dict](dict.md)
- [row, trx, lock](row-trx-lock.md)
- [srv and recovery](srv.md)
- [History](history.md) — the designs from before the code
