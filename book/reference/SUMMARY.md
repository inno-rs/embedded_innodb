<!-- The order of the reference pages, read by `cargo run -p book`. -->

[Introduction](introduction.md)
[Getting started](getting-started.md)

# InnoDB concepts: rules and limits

- [Overview of the storage engine](concepts/overview.md)
  - [Tablespaces, pages, extents and segments](concepts/tablespaces.md)
  - [Clustered and secondary B+trees](concepts/btrees.md)
  - [Records: redundant and compact](concepts/records.md)
  - [The buffer pool and LRU](concepts/buffer-pool.md)
  - [Mini-transactions, WAL and redo](concepts/mtr-wal.md)
  - [Undo logs, MVCC and read views](concepts/undo-mvcc.md)
  - [Locking](concepts/locking.md)
  - [Purge](concepts/purge.md)
  - [Reading as of an LSN](concepts/read-at-lsn.md)
  - [Crash recovery](concepts/recovery.md)
  - [The data dictionary](concepts/dictionary.md)

# Architecture of this crate

- [Layers and module map](architecture/overview.md)
  - [Module naming convention](architecture/naming.md)
  - [Leaf layers: mach, ut, fut, data, rem](architecture/leaf.md)
  - [os and fil: file I/O](architecture/os-fil.md)
  - [buf: the buffer pool and page guards](architecture/buf.md)
  - [buf: three pools from the same parts](architecture/buf-design.md)
  - [mtr and log: mini-transactions and redo](architecture/mtr-log.md)
  - [fsp: space management](architecture/fsp.md)
  - [page and btr: index pages and B+trees](architecture/btr.md)
  - [Normalised keys](architecture/normalized-keys.md)
  - [dict: the data dictionary](architecture/dict.md)
  - [row, trx, lock: rows and transactions](architecture/row-trx-lock.md)
  - [srv and recovery: startup and shutdown](architecture/srv.md)
  - [History: the first designs](architecture/history.md)

# On-disk format

- [Format overview](on-disk/overview.md)
  - [FIL header and trailer](on-disk/fil-page.md)
  - [FSP header, extent descriptors and inodes](on-disk/fsp.md)
  - [Index page layout](on-disk/index-page.md)
  - [Record format](on-disk/records.md)
  - [Redo log format](on-disk/redo-log.md)

# API

- [Rust API design and ib_* mapping](api/overview.md)
  - [C ABI](api/c-abi.md)
  - [Error codes](api/errors.md)

# Contributing

- [Development workflow](contributing/overview.md)
  - [Testing](contributing/testing.md)
  - [Scenario tests](contributing/scenarios.md)
  - [Differential testing and oracles](contributing/differential.md)
  - [Conformance suite](contributing/conformance.md)
  - [Coding guidelines](contributing/guidelines.md)
  - [History: the order of work](contributing/roadmap.md)

# Performance

- [Benchmarking](performance/benchmarking.md)
  - [Results log](performance/log.md)

---

[Glossary](glossary.md)
