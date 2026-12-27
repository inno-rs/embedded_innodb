# Introduction

`inno-rs` is a Rust port of **Embedded InnoDB 1.0.6**, the stand-alone,
library form of the InnoDB storage engine that was published by Innobase/Oracle
(and later continued as HailDB). Embedded InnoDB gives an application a
transactional, crash-safe, B+tree based key/row store with no SQL layer and no
server process: you link it in, open a few files, and talk to it through a C API
of 111 `ib_*` functions.

This reference is for two audiences:

- **Contributors** who want to understand how InnoDB works and how this crate is
  put together, layer by layer.
- **Users** who want to know what the library offers and how the Rust API maps
  onto the original `ib_*` API.

## Goals

The project direction is settled:

1. **API compatibility.** An idiomatic Rust API with the *same semantics* as the
   `ib_*` functions declared in Embedded InnoDB's `api0api.h`, plus an
   `extern "C"` ABI and a C header so existing C programs can link
   against it.
2. **On-disk compatibility.** Data files and redo logs are byte-compatible with
   Embedded InnoDB 1.0.6, if the key format of 1.0.6 is chosen. A database created
   by the C library should open with this crate.
3. **Conformance.** The original Embedded InnoDB test programs (`ib_test1.c`,
   `ib_cursor.c`, `ib_deadlock.c`, `ib_recover.c`, ...) are ported and pass.
4. **Safety.** Rust ownership is used to make the classic InnoDB bug classes
   (leaked page latches, unbalanced buffer fixes, writing a page before its redo
   is durable) hard or impossible to express.

The authoritative compatibility specs live next to the code, in
[`docs/compat/`](https://github.com/inno-rs/inno-rs/tree/main/docs/compat):
`API.md`, `ON_DISK.md`, `CONFORMANCE.md` and `ROADMAP.md`. The [chapters](index.html) explain
the *why*, this reference has the rules and the *how*, and those files hold the exhaustive
tables.

## Status

The engine works. It runs transactions with MVCC and crash recovery, through the
[Rust API](api/overview.md) and the [C ABI](api/c-abi.md), and is tested against the
C library of 1.0.6. It isn't hardened for production, and the API and the layout of
the files may still change. Compressed tables, the internal SQL parser and the
adaptive hash index are out of scope.

New indexes use [a key format of their own](architecture/normalized-keys.md), which
1.0.6 can't read. The format of 1.0.6 is still there as a setting.

All pages describe the engine as it is today. Two of them don't, and say so in their first
lines: the [first designs](architecture/history.md) and the
[order of work](contributing/roadmap.md). The [results log](performance/log.md) is a log, so
each entry is about the day on which it was written.

## How the book is organised

- **[The chapters](index.html)** explain how the engine works, with animations. Begin
  there. This reference is for looking things up, and its pages link to the chapter that
  explains the idea.
- **InnoDB concepts** has the rules, the limits and the differences from 1.0.6, one page for
  each subject.
- **Architecture** says where all of this is in the code.
- **On-disk format** walks through the bytes.
- **API** describes the Rust API, the C ABI and the error codes.
- **Contributing** covers workflow, testing, conformance and the coding rules.
- **Performance** has the method of the benchmarks and all results.

## Licensing note

Embedded InnoDB is GPL-licensed C code. This crate is an independent
re-implementation: contributors may *read* the original to understand behaviour
and formats, but must express it in their own words and code rather than copying
source.
