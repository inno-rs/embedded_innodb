# Development workflow

## Branches and pull requests

- `main` is protected; all changes land through pull requests.
- Name branches by intent: `feat/<area>-<thing>`, `fix/<area>-<thing>`,
  `docs/<thing>`, `refactor/<area>`. The area is the InnoDB module prefix
  (`buf`, `mtr`, `fsp`, ...).
- The subject of a commit begins with the module or area:
  `buf: a shutdown ends after a panic in the pool`. The body has two short parts,
  `**Background**` and `**Implementation**`. (Older commits use Conventional Commits.)
- Keep PRs to one layer where possible. A rewrite of a layer can be split into
  "add new implementation behind the old API" → "migrate callers" → "delete old
  code".
- Open a draft PR early for design feedback on anything touching an interface
  between layers (page guards, mtr, `Error`).

## Before pushing

```sh
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test
cargo run -p book        # if you touched book/
```

`src/lib.rs` has `#![deny(warnings)]`, so warnings fail the build.

## Where to look things up

- Concepts and design: the book.
- Exact formats and API contracts:
  [`docs/compat/`](https://github.com/inno-rs/inno-rs/tree/main/docs/compat).
- Behaviour questions: the Embedded InnoDB 1.0.6 source. Contributors commonly
  keep a local copy next to the repository. It is GPL-licensed: read it to
  understand behaviour and formats, then write the Rust in your own words — do not
  paste or transliterate source. Cite the C function name in a doc comment
  (`/// Port of fseg_alloc_free_page_low.`) so reviewers can compare.

## Documentation

- Every public type and function gets a doc comment saying what it does and which
  C function it corresponds to.
- When you change a layer's design, update its page under
  [Architecture](../architecture/overview.md) in the same PR. These pages describe the code of
  today. An idea is explained once, in a chapter, and the reference links to it.
- Code blocks in the book name their language (`rust`, `sh`, or `text` for plain
  output) and are shown in the Atom One Dark theme. For another language, add its
  rules to `book/chapters/js/shell.js`.
- On-disk format facts belong in `docs/compat/ON_DISK.md`; the book links to it
  rather than duplicating tables.
