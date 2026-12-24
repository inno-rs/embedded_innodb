# Coding guidelines

These rules exist because each one prevents a class of bugs that the rewrite is
specifically fixing.

## Unsafe policy

- `unsafe` is allowed only in a small number of low-level modules: frame
  allocation and access in `buf`, raw latch implementation in `sync`, and the C ABI
  shim. Everything above `buf` — `fsp`, `page`, `rem`, `btr`, `row`, `trx`, `lock`,
  `dict` — must be safe Rust.
- Every `unsafe` block has a `// SAFETY:` comment explaining which invariant makes
  it sound.
- No `unsafe impl Send`/`Sync` without a written argument in the type's docs.
- No raw pointers in types that are passed between layers. A `Record` or `Page`
  view is a borrow of a guard's frame (`&'g [u8]`), not a `*mut u8`.
- No creating `&mut` from `&self` (e.g. building a mutable slice over a shared
  frame). If you need mutation, you need an X-latch, and the guard gives you the
  access path.

## No manual pin/latch pairs

- Do not write code that calls "fix" and later "unfix", or "latch" and later
  "unlatch". Acquire a guard (`PageReadGuard`, `PageWriteGuard`, `PageFix`) or ask
  the mtr for one; release happens on drop or at mtr commit.
- Do not keep a page's frame reference beyond the guard; the borrow checker will
  stop you if the view types are used.
- Release a latch early only through the mtr's savepoint APIs, which check that the
  page was not modified.
- Do not mark pages dirty or add them to the flush list by hand; the mtr does it at
  commit for every written guard.

## Every page write is logged

- Modify pages only through the mtr's `PageWriter` (or higher-level helpers built
  on it). A write that bypasses it will not be redone after a crash.
- If you add a new kind of modification, add its `MLOG_*` record writer *and* its
  parser/applier for recovery in the same PR, with a test that applies the log to
  a copy of the page and compares bytes.
- `MtrLogMode::None` is only for pages that are about to be fully initialised and
  logged in another way (and for tests); justify it in a comment.

## Big-endian via `mach_*`

All integers on disk are big-endian (with the documented exception of floating
point column values). Always use `mach_read_from_n` / `mach_write_to_n` and the
compressed-integer helpers in `mach0data`. Do not use `to_le_bytes`,
`from_le_bytes`, or `to_ne_bytes` for on-disk data.

At the time of writing, little-endian encoding is still used for on-disk fields in
`buf0flu.rs` (page LSN and checksum stamping), `fut0lst.rs` (file list nodes),
`btr0btr.rs` (node pointer child page numbers),
`fil0fil.rs` (space id on tablespace creation) and `log0log.rs` (log block
headers). These are compatibility bugs to fix during the respective rewrites;
`grep -rn "_le_bytes" src/` is a quick audit.

## Header fields

The FIL header and the index page header are structs: `FilHeader`, and
`IndexPage`, which has the fields of both. Read a field in place, and write it with
`set!`, which takes the offset and the width from the field:

```rust
let next = FilHeader::of(page).next.get();
let n = IndexPage::of(page).page.n_recs.get();

set!(page, IndexPage, fil.next, 5u32);    // MLOG_4BYTES
set!(page, IndexPage, page.n_recs, 7u16); // MLOG_2BYTES
```

- `set!` makes the `PageWrite` call for that width. An `MtrPage` logs it. Wrap a
  slice in `Unlogged` only if the change is logged in another way, for example by
  the record of a whole insert.
- The slice must start where the struct does. `of` panics if it is too short; use
  `ref_from_prefix` where that has to be an error.
- The base and the nodes of a file list are `ListBase` and `ListNode`. Give an
  address field a `FilAddr`, as in `set!(node, ListNode, next, addr)`. It is
  written as two records, the page number and the offset.
- In `src/fsp` the structs are `SpaceHeader` (`SpacePage` from the start of page
  0), `ExtentDescr`, `SegInode` and `SegHeader`. Use them through the views
  `FspHeader`, `Xdes`, `Inode` and `FsegHeader`, which check the length once.
- In `src/trx` the structs are `UndoFrame` (an undo log page from its start),
  `UlogHeader`, `RsegPage` and `TrxSysPage`. Use them through the views `UndoPage`,
  `UndoLogHeader`, `RsegHeader` and `TrxSysHeader`.
- Header structs must not derive `IntoBytes`. Without it a mutable view does not
  compile, so no write can miss its redo record. The structs of the log files in
  `log0types.rs` do derive it: they are not pages, and writing them is not logged.
- On a page that may be compressed, use the functions that also change the
  compressed copy, such as `btr_page_set_next` or `page_header_set_field_zip`.

## Latch order

Acquire latches in InnoDB's order: dictionary latch → index tree latch → B+tree
pages top-down and left-to-right → FSP space latch → FSP header page → inode
pages → extent descriptor pages → the page being allocated. Undo and
rollback-segment pages come after index pages. Debug builds check the order; do
not suppress the check.

## Errors and assertions

- Return `Result<_, Error>` for anything that can fail due to input, I/O, space or
  concurrency. Do not use `Result<_, String>` or `Option` to signal errors.
- Use `ut_a!` for invariants whose violation means corruption (always checked) and
  `ut_ad!` for debug-only checks, mirroring 1.0.6. Do not `unwrap()` on
  conditions that a user or the disk can cause.

## Style

- `cargo fmt` (the repository has `rustfmt.toml`) and `cargo clippy -D warnings`
  are mandatory.
- Prefer methods on types over free functions with InnoDB prefixes for new code,
  but keep the C name in a doc comment.
- Avoid `Arc<Mutex<T>>` as a default for shared engine components; give each
  component interior locking with the granularity InnoDB uses (e.g. separate pool,
  flush list and log mutexes), and document what each lock protects.
