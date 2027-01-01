# Compatibility Roadmap: Embedded InnoDB 1.0.6

Target: Embedded InnoDB **1.0.6.6750** (`IB_API_VERSION` 3.0.0).

Reference source: https://github.com/nextgres/oss-embedded-innodb, commit
`20f627d05773b6fdc7eb25059882e10e96dc6525` ("Embedded InnoDB 1.0.6.6750"), GPLv2
(`COPYING`, plus `COPYING.Google`, `COPYING.Percona`, `COPYING.Sun_Microsystems`
for contributed code). HailDB (the later fork, https://github.com/nextgres/oss-haildb
commit `eb63370df70f6c85ba5af6522a0d11d29a0ff09f`) is a secondary reference only.
Where the two disagree, **1.0.6 wins**.

The reference is GPL code. We read it and cite it. We do not copy it into this
repository. Each Rust module is a re-implementation that follows the reference's
behaviour and on-disk format.

Companion documents:

- [API.md](API.md): the `ib_*` API inventory, its current status in Rust, and the list of differences in behaviour.
- [ON_DISK.md](ON_DISK.md): the byte layouts that must match, and the places where the current code differs.
- [CONFORMANCE.md](CONFORMANCE.md): the reference test programs and how we port them.

## Goals

1. **Rust API.** An idiomatic Rust API with the same semantics as the ib_* functions in
   `include/api0api.h`. It uses RAII handles (trx, cursor, tuple), `Result<_, IbError>`
   where `IbError` maps 1:1 onto `ib_err_t`, and no `todo!()` on any public path.
2. **C ABI.** An `extern "C"` layer (crate feature `capi`, built as `staticlib` and
   `cdylib`) plus a generated `innodb.h`. With these, existing C programs, including the
   reference `tests/*.c`, compile and link unchanged. Enum values, struct sizes and
   callback signatures must match exactly.
3. **On-disk format.** System tablespace, `.ibd` files and `ib_logfile*` must be
   byte-compatible in both directions. A data directory written by 1.0.6 must open in
   Rust, and the reverse must also work.

## Layer plan

The work proceeds bottom-up. A layer is started only when the layers it depends on
meet their definition of done (DoD). C line counts are `wc -l` of the reference `.c`
files. Headers and `.ic` inline files add roughly 40% on top.

### Global definition of done (applies to every layer)

- No `todo!()` or `unimplemented!()` on reachable paths. `#![deny(warnings)]` stays clean.
- All on-disk constants and offsets used by the layer match ON_DISK.md, and a test
  asserts each value.
- Unit tests and the layer's integration tests pass under `cargo test` with the default
  parallel runner. Every test uses its own `tempfile` directory and its own instance
  state, so tests share no process-wide singletons.
- The public API of the layer is written down in module docs. Later layers must not
  need breaking changes to it ("API settled").
- Each public function cites the reference function it ports (`// ref: btr/btr0cur.c btr_cur_search_to_nth_level`).

### L0: Foundations (keep and audit)

| Ref files | C LOC | Rust today |
|---|---|---|
| `mach/mach0data.c` (+ `include/mach0data.ic`) | 134 (+~800 inline) | `src/mach` (keep) |
| `ut/*.c` (`ut0byte`, `ut0rnd`, `ut0ut`, `ut0mem`, `ut0list`, `ut0vec`) | 1,910 | `src/ut` (keep; `ut_fold_*` must equal the reference exactly because checksums depend on them) |
| `fut/fut0lst.c` | 530 | `src/fut` (keep) |
| `rem/rem0rec.c`, `rem/rem0cmp.c` | 2,931 | `src/rem` (keep; audit compact and redundant formats) |
| `data/data0data.c`, `data/data0type.c` | 1,088 | `src/data` (keep; audit `dtype` prtype/mtype values) |
| `page/page0page.c`, `page/page0cur.c` | 4,630 | `src/page` (keep layout; fix checksum, see ON_DISK.md) |
| `dyn`, `mem`, `sync`, `thr`, `ha` | ~7,000 | Replaced by Rust std, `parking_lot` and ownership. Do not port. |

"Keep" means the module structure stays, but the format bugs listed in ON_DISK.md section 10 must be fixed first. They include: the compressed-int encoding in `mach0data.rs` (MySQL 8 style, not 1.0.6), `ut_fold_string` using xxh3, little-endian `fut0lst.rs` addresses, `PAGE_DATA` = 150 (must be 94), off-by-one page direction constants, infimum/supremum strings, and the page checksum.

Depends on: nothing.
DoD: golden byte tests for mach (compressed ints, `dulint`/`ib_uint64`), `ut_fold_binary`
and `ut_fold_ulint_pair`, both record formats (build a record and compare bytes against
hand-built fixtures from ON_DISK.md), and page create, insert and directory maintenance.

### L1: os / fil

| Ref files | C LOC |
|---|---|
| `os/os0file.c` | 4,537 |
| `os/os0proc.c`, `os0sync.c`, `os0thread.c` | 1,341 (mostly replaced by std) |
| `fil/fil0fil.c` | 5,005 |

Scope: file create, open, extend and read/write at page granularity, with aio replaced by
a sync thread pool or `io_uring` behind a trait. The fil space and node cache. Tablespace
id allocation. Single-table `.ibd` create, open and delete. `fil_space_t` flags.
Big-endian FIL header I/O only.
Depends on: L0.
DoD: creating `ibdata1` of N pages yields the reference page-0 header bytes. All
`fil0fil.rs` header writes use `mach_write_to_*` (big-endian). `.ibd` create, open and
delete work. Opening the space by id from the tablespace header works.

### L2: Buffer pool (RAII page guards)

| Ref files | C LOC |
|---|---|
| `buf/buf0buf.c` | 4,266 |
| `buf/buf0flu.c` | 1,447 |
| `buf/buf0lru.c` | 2,254 |
| `buf/buf0rea.c` | 661 |
| `buf/buf0buddy.c` | 707 (zip only; ported as an accounting allocator, see design/buffer-pool.md section 10.3) |
| doublewrite part of `trx/trx0sys.c` | ~400 |

Scope: page hash, LRU, flush list, and `oldest_modification`/`newest_modification`.
Shared and exclusive latched page guards (`PageGuard<'pool, S|X>`) whose `Drop` releases
the latch and buffer-fix. Flush writes the FIL trailer and checksum with the 1.0.6
algorithm (`buf_calc_page_new_checksum` / `old_checksum`, or `BUF_NO_CHECKSUM_MAGIC`
when `checksums=false`). Corruption check on read (`buf_page_is_corrupted`). The
doublewrite buffer uses the reference layout in the trx-sys page.
Depends on: L1.
DoD: no little-endian writes left in `buf0flu.rs`. The CRC32 and xxhash checksums are
removed from the on-disk path (they may remain only for in-memory use). A page flushed by
Rust passes the reference corruption-check algorithm, as re-implemented in tests, and the
reverse also holds. Latch-order rules are written down.

### L3: Mini-transactions and redo log

| Ref files | C LOC |
|---|---|
| `mtr/mtr0mtr.c` | 365 |
| `mtr/mtr0log.c` | 612 |
| `log/log0log.c` | 3,514 |
| `dyn/dyn0dyn.c` | 65 |

Scope: `Mtr` with a memo of page guards, released in LIFO order at commit. mlog record
encoding with every `MLOG_*` type number from `include/mtr0mtr.h`, compressed
space and page numbers, `MLOG_SINGLE_REC_FLAG` and `MLOG_MULTI_REC_END`. Log buffer, log
groups and files: `ib_logfile0..n`, file header, two checkpoint blocks, 512-byte blocks
with header and trailer checksum. Group commit and flush-to-LSN. Checkpoints. Margin
checks.
Depends on: L2 (mtr commit adds dirty pages to the flush list with LSNs).
DoD: every page-modifying helper in L0, L2 and L4+ logs through mtr. Log files created by
Rust carry the reference header and checkpoint bytes. A redo-parse round-trip test covers
every record type. LSN is 64-bit and matches reference semantics.

### L4: File space management (fsp)

| Ref files | C LOC |
|---|---|
| `fsp/fsp0fsp.c` | 4,315 |
| `fut/fut0fut.c`, `fut/fut0lst.c` | 561 |

Scope: space header, XDES pages, free, free-frag and full-frag lists, segment inodes,
fseg create, allocate and free (fragment pages then extents), space extension, and
reserved extents (`fsp_reserve_free_extents`). Every change is logged.
Depends on: L3.
DoD: bootstrapping a fresh system tablespace allocates fixed pages 0–7 (fsp header, ibuf
bitmap, inode, ibuf header and root, trx sys, first rseg, dict header) at the same page
numbers as `srv0start.c`/`fsp_header_init`. The fsp state after N allocations and frees
matches the reference layout.

### L5: B-tree and persistent cursor

| Ref files | C LOC |
|---|---|
| `btr/btr0btr.c` | 3,801 |
| `btr/btr0cur.c` | 4,951 |
| `btr/btr0pcur.c` | 556 |
| `btr/btr0sea.c` | 1,926 (adaptive hash: optional; 1.0.6 turns it off with `adaptive_hash_index=true`, because it takes the setting the wrong way round, see `API.md`) |
| `page/page0cur.c`, `page/page0page.c` | 4,630 (from L0) |
| `page/page0zip.c` | 4,713 (codec ported in `src/page/page0zip*.rs`, oracle-checked; `page_zip_reorganize` and the zip branches of page0page/page0cur ported with redo and recovery; the B-tree integration pending) |

Scope: create and free the index tree (root with fseg headers for leaf and non-leaf
segments). Search to nth level in every search mode. Optimistic and pessimistic
insert, update and delete. Page split and merge. Node pointers carry the child page
number as the last field, 4 bytes, big-endian. Externally stored fields (BLOB pages,
20-byte extern reference). Persistent cursor store and restore. Every step is
mtr-logged.
Depends on: L4.
DoD: a node pointer stores the child page number in the reference layout (see
`btr0btr.rs:308` in ON_DISK.md). The `btr0cur.rs` `todo!` is gone. A random
insert/delete stress test passes `btr_validate_index`, and the tree's pages
byte-compare with hand-built expectations for small cases. Cursor restore works after
another thread splits the page.

### L6: Dictionary persistence

| Ref files | C LOC |
|---|---|
| `dict/dict0boot.c` | 468 |
| `dict/dict0crea.c` | 1,543 |
| `dict/dict0dict.c` | 4,943 |
| `dict/dict0load.c` | 1,535 |
| `dict/dict0mem.c` | 304 |
| `ddl/ddl0ddl.c` | 1,919 |

Scope: dictionary header page, plus the creation of SYS_TABLES, SYS_COLUMNS, SYS_INDEXES
and SYS_FIELDS at bootstrap with the reference ids and index roots. Table, column, index
and field rows are encoded exactly as in `dict0crea.c`. Loading tables from the system
tables. The dictionary cache. Row and table/index id allocation via the dict header.
DDL (create, drop, rename and truncate for tables; create and drop for indexes; drop
database).
**Design decision:** 1.0.6 implements several DDL operations as internal SQL procedures
run through `que_eval_sql` (pars/eval/que: about 15k LOC). Examples: rename and truncate
renumbering (`ddl0ddl.c:1106`), drop index (`:1191`), foreign-key system table creation
(`dict0crea.c:1265`, `:1338`), and drop of all foreign keys (`ddl0ddl.c:1613`). We do
**not** port the SQL parser for this. Each of these procedures is re-implemented as
direct row operations against the system tables, and the resulting system-table rows must
be identical. `SYS_FOREIGN` and `SYS_FOREIGN_COLS` must still be created and read for
format compatibility.
Depends on: L5. Full DDL atomicity needs L8, so L6 ships first with single-mtr bootstrap
and non-transactional DDL. The DDL then becomes transactional in L8.
DoD: a fresh database has a dict header and SYS_* B-trees byte-compatible with the
reference. Tables created by Rust reload after restart. Name rules (`db/table`) match
`ib_tablename`.

### L7: Row operations

| Ref files | C LOC |
|---|---|
| `row/row0ins.c` | 2,535 |
| `row/row0upd.c` | 2,219 |
| `row/row0sel.c` | 3,942 |
| `row/row0row.c` | 763 |
| `row/row0ext.c` | 115 |
| `row/row0prebuilt.c` | 233 |
| `row/row0merge.c` | 2,353 (index build on non-empty tables) |

Scope: build index entries from rows, with system columns DB_ROW_ID, DB_TRX_ID and
DB_ROLL_PTR. Clustered and secondary insert, including duplicate-key checks. Update in
place versus delete-mark plus insert. Delete marking. Select with prebuilt templates and
search or match modes. Secondary index to clustered index lookup.
Depends on: L6. Locking and undo calls go through traits that are no-ops until L8 and L9
land.
DoD: rows written by Rust decode with the reference record and column encoding,
including signed-int sign-bit flips and float/double byte order. The ib_cursor, ib_search
and ib_update scenarios pass single-threaded.

### L8: Transactions, undo and MVCC

| Ref files | C LOC |
|---|---|
| `trx/trx0trx.c` | 2,048 |
| `trx/trx0sys.c` | 1,435 |
| `trx/trx0rseg.c` | 291 |
| `trx/trx0undo.c` | 2,055 |
| `trx/trx0rec.c` | 1,598 |
| `trx/trx0roll.c` | 1,141 |
| `trx/trx0purge.c` | 1,223 |
| `read/read0read.c` | 541 |
| `row/row0undo.c`, `row0uins.c`, `row0umod.c` | 1,554 |
| `row/row0vers.c` | 746 |
| `row/row0purge.c` | 693 |

Scope: the trx sys page (max trx id store, rseg slots). Rollback segments, undo
segments and logs (insert and update), and undo records in the reference compressed
encoding. Commit and rollback, including partial rollback and savepoints used
internally. Read views for every `ib_trx_level_t`. Version building for consistent
reads. The purge thread.
Depends on: L7.
DoD: undo pages byte-compatible. Rollback restores the exact prior bytes. Consistent reads
are correct under concurrent writers, checked by a property test. Purge reclaims
delete-marked records. DDL from L6 is atomic.
Status: the transaction side is in `src/trx` and `src/read`: undo pages, segments,
logs and records (byte-checked against the C oracle), `trx_sys` and rollback segments
in memory, the transaction lifecycle (commit, prepare, rollback, savepoints, recovery
of transactions from undo logs), read views and version building, and purge (also run
over C-written history in the oracle test). The row side plugs in through hook traits:
`trx0roll::RowUndo` (`row_undo_ins` / `row_undo_mod`), `trx0purge::RowPurge`
(`row_purge`), `read::row0vers::VersionBuilder` (record versions for consistent reads)
and `trx0rec::ExtPrefix` (BLOB prefixes in undo records). Page writes are logged
through mini-transactions (P5) and run over the buffer pool.

### L9: Locking

| Ref files | C LOC |
|---|---|
| `lock/lock0lock.c` | 5,626 |
| `lock/lock0iter.c` | 107 |

Scope: table locks (IS, IX, S, X, AUTO_INC) and record locks (ordinary, gap and next-key,
insert intention). Implicit-to-explicit conversion. Waits with timeout
(`lock_wait_timeout`). Deadlock detection that chooses a victim the way the reference
does.
Depends on: L8. The existing `src/lock` (≈1.8k LOC, with tests) is audited against the
reference rather than rewritten.
DoD: the ib_deadlock scenario reports `DB_DEADLOCK` to the same victim. The ib_mt_*
stress tests run without lost updates or hangs.

### L10: Crash recovery and server lifecycle

| Ref files | C LOC |
|---|---|
| `log/log0recv.c` | 3,807 |
| `srv/srv0start.c` | 2,172 |
| `srv/srv0srv.c` | 2,689 |
| `ibuf/ibuf0ibuf.c` | 3,662 (see note) |

Scope: redo scan from the last checkpoint and parse into a per-page hash. Apply on page
read (or batch apply). Then roll back incomplete transactions and resume purge. The
startup sequence: create or open the system tablespace and log files, and check for size
or format mismatch. Background threads (master, purge, log flusher, error monitor).
Shutdown modes (`IB_SHUTDOWN_NORMAL`, `NO_IBUFMERGE_PURGE`, `NO_BUFPOOL_FLUSH`).
`force_recovery` levels.
**Insert buffer note:** the ibuf header and root pages must be created at bootstrap so
the format stays compatible. The Rust engine never buffers changes, so it acts as if
change buffering is permanently disabled. But a data directory from the reference may
contain unmerged ibuf records. Two options: (a) port the ibuf merge path, or (b) refuse
to open with a clear error unless the reference was shut down slowly. Decision is
deferred to this layer. The minimum is (b) plus a detector.
Depends on: L3 to L9.
DoD: a kill-9 test at random points recovers to a consistent state, and ib_recover passes.
A clean shutdown leaves the log at a checkpoint that the reference would accept.

### L11: Rust ib_* API

| Ref files | C LOC |
|---|---|
| `api/api0api.c` | 6,464 |
| `api/api0cfg.c` | 1,350 |
| `api/api0misc.c` | 362 |
| `api/api0status.c` | 254 |
| `api/api0ucode.c` | 209 |
| `api/api0sql.c` | 260 (`ib_exec_sql` / `ib_exec_ddl_sql`: deferred, needs pars) |

Scope: everything in API.md. The existing `src/api/api0kv.rs` becomes a thin convenience
layer over the real API, or is retired.
Depends on: L10.
DoD: every API.md entry is marked "exists" (except documented deferrals). The Rust ports
of the reference tests (CONFORMANCE.md Phases 1–4) pass in parallel.

### L12: C ABI

Scope: a `capi` module with an `extern "C"` function for every ib_* symbol. Opaque
handles are boxed Rust objects. `ib_err_t` and the other enums are `#[repr(C)]` with the
reference values. `cbindgen` (or a hand-maintained header checked by a test) produces a
header that matches the declarations in `api0api.h`. Logger and callback function-pointer
types are supported. Panics are caught at the FFI boundary and mapped to `DB_ERROR`.
Stable Rust cannot define a C-variadic function, and `ib_cfg_set(const char*, ...)` is
variadic. It therefore needs a small C shim, compiled with the `cc` crate, that reads
the `va_list` and forwards to a non-variadic Rust entry point.
Depends on: L11.
DoD: the original `tests/*.c` compile and link unchanged against our header and library
and pass in CI (CONFORMANCE.md Phase 5). Cross-engine data-directory round-trips pass.
Status: the surface is done (crates `innodb-capi`, `innodb-capi-abi`, `innodb-capi-ctest`
under `capi/`; header `capi/include/innodb.h`; C shim `capi/shim/cfg.c`). The original
test programs compile and link in CI; running them waits for L1-L11.

## Deferred or out of scope (revisit after L12)

| Area | Ref | LOC | Why deferred |
|---|---|---|---|
| Compressed tables (`ROW_FORMAT=COMPRESSED`, zip pages, buddy allocator) | `page0zip.c`, `buf0buddy.c` | 5,420 | Large, and only needed for `ib_zip`/`ib_compressed` and the `IB_TBL_COMPRESSED` format. `ib_table_schema_create` validates `IB_TBL_COMPRESSED` schemas as 1.0.6 and compressed tables written by the C library are loaded and read; `ib_table_create` / `ib_index_create` on compressed tables return `DB_UNSUPPORTED` until the dictionary creates their trees with `btr_create_index`. The page codec (`page0zip.c` without `page_zip_reorganize`) and the `MLOG_ZIP_*` records are ported, compressed tablespaces are read through fil/fsp and the buffer pool, the page layer maintains compressed index pages and recovery applies redo to them, the B-tree takes the compressed paths (tree shapes identical to C at 1K-16K) and stores long columns in compressed BLOB pages; the insert buffer buffers and merges inserts into compressed pages as 1.0.6 (byte-identical merges with C, `c_oracle_ibuf_zip`). |
| Internal SQL parser, `ib_exec_sql`, `ib_exec_ddl_sql` | `pars/*`, `eval/*`, `que/*`, `api0sql.c` | ~15,000 | DDL is re-implemented natively (L6). The public SQL entry points stay unsupported unless a test needs them. |
| Adaptive hash index | `btr0sea.c`, `ha/*` | ~2,700 | Performance only, with no on-disk impact. |
| Insert buffer merge | `ibuf0ibuf.c` | 3,662 | See L10 note. |
| Online index build via merge sort | `row0merge.c` | 2,353 | Index creation can fall back to a row-by-row build, which gives the same on-disk result. |

## Size summary

| Layer | Approx. ref C LOC to port |
|---|---|
| L0 Foundations (audit) | ~11k (mostly done) |
| L1 os/fil | ~10k (aio and OS shims shrink a lot) |
| L2 buf | ~9k |
| L3 mtr/log | ~4.5k |
| L4 fsp | ~4.9k |
| L5 btr/pcur | ~11k (+4.7k zip deferred) |
| L6 dict/ddl | ~10.7k |
| L7 row | ~12k |
| L8 trx/undo/MVCC | ~13k |
| L9 lock | ~5.7k |
| L10 recovery/srv | ~8.7k (+3.7k ibuf) |
| L11 API | ~8.6k |
| L12 C ABI | new code |
