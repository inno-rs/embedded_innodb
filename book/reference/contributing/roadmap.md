# Roadmap

The detailed, maintained plan with milestones and exit criteria is in
[`docs/compat/ROADMAP.md`](https://github.com/inno-rs/embedded_innodb/blob/main/docs/compat/ROADMAP.md).
This page summarises the order of work and the reasoning. All layers below are built.

## Order of work

The rewrite goes **bottom-up**, because each layer's correctness depends on the
guarantees of the layers below it:

0. **Stabilise.** Tests pass in parallel, clippy is clean, CI runs on every PR,
   this book and the `docs/compat` specs exist.
1. **os / fil** — positioned I/O behind a trait, tablespace registry, fault
   injection for tests.
2. **buf** — buffer pool with RAII page guards, correct fix counts and latches,
   1.0.6 checksums, flush list, LRU, doublewrite.
3. **mtr + log** — mtr owning its guards, `PageWriter`, the commit protocol, redo
   log buffer and files, group commit, checkpoints; WAL enforced in the flusher.
4. **fsp** — space, extent and segment allocation through the mtr, byte-compatible.
5. **btr** — search with latch coupling, insert/delete/split/merge, persistent
   cursor store/restore, external fields.
6. **dict** — dictionary header, `SYS_*` tables, bootstrap and load.
7. **row** — insert, update, delete, select on tuples.
8. **trx / undo / MVCC** — transaction system, rollback segment, undo records,
   rollback, read views, purge.
9. **lock** — integrate the existing lock queues with real waits, timeouts,
   implicit locks and inheritance.
10. **Crash recovery** — redo scan/apply, file operation replay, rollback of
    incomplete transactions, doublewrite restore.
11. **API + C ABI** — the Rust API, the `extern "C"` shim and generated header;
    conformance programs ported and passing.

Layers are kept or rewritten as follows: `mach`, `ut`, `fut`, `data`, `rem` and the
`page`/`fsp` *layouts* are kept (with byte-order fixes); everything else is
rewritten in the order above.

## How to help

- Pick an item from the current milestone in `ROADMAP.md` and comment on its
  issue before starting.
- Byte-order audit items and missing format tests are good first contributions:
  they are local, well specified and easy to review.
