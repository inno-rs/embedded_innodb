# Introduction

`embedded_innodb` is a Rust port of **Embedded InnoDB 1.0.6**, the stand-alone,
library form of the InnoDB storage engine that was published by Innobase/Oracle
(and later continued as HailDB). Embedded InnoDB gives an application a
transactional, crash-safe, B+tree based key/row store with no SQL layer and no
server process: you link it in, open a few files, and talk to it through a C API
of roughly 150 `ib_*` functions.

This book is a narrative guide for two audiences:

- **Contributors** who want to understand how InnoDB works and how this crate is
  being put together, layer by layer.
- **Users** who want to know what the library will offer, how the Rust API maps
  onto the original `ib_*` API, and what is and is not ready yet.

## Goals

The project direction is settled:

1. **API compatibility.** An idiomatic Rust API with the *same semantics* as the
   `ib_*` functions declared in Embedded InnoDB's `api0api.h`, plus an
   `extern "C"` ABI and a generated C header so existing C programs can link
   against it.
2. **On-disk compatibility.** Data files and redo logs are byte-compatible with
   Embedded InnoDB 1.0.6. A database created by the C library should open with
   this crate and vice versa.
3. **Conformance.** The original Embedded InnoDB test programs (`ib_test1.c`,
   `ib_cursor.c`, `ib_deadlock.c`, `ib_recover.c`, ...) are ported and pass.
4. **Safety.** Rust ownership is used to make the classic InnoDB bug classes
   (leaked page latches, unbalanced buffer fixes, writing a page before its redo
   is durable) hard or impossible to express.

The authoritative compatibility specs live next to the code, in
[`docs/compat/`](https://github.com/inno-rs/embedded_innodb/tree/main/docs/compat):
`API.md`, `ON_DISK.md`, `CONFORMANCE.md` and `ROADMAP.md`. This book explains the
*why* and the *how*; those files hold the exhaustive tables.

## Status: early, and being rewritten

Be clear-eyed about where things stand:

- The **leaf layers** — byte-order helpers (`mach`), utilities (`ut`), file-list
  helpers (`fut`), typed data tuples (`data`) and the record layer (`rem`) — and
  the page/extent/segment *layouts* in `page` and `fsp` are in reasonable shape
  and will be kept.
- The **middle of the stack is being rewritten bottom-up**: file I/O (`os`/`fil`),
  the buffer pool (`buf`), mini-transactions and redo (`mtr`/`log`), then `fsp`
  allocation, `btr`, the persistent data dictionary, rows, transactions and
  undo, locking, crash recovery, and finally the public API and C ABI.
- Today there is **no usable public API**. `api::api0kv::KeyValueStore` is an
  internal test facade, not the planned API. Nothing is persisted in a
  recoverable way yet: mini-transaction commit does not write redo, and several
  on-disk fields are written in the wrong byte order (see
  [Coding guidelines](contributing/guidelines.md#big-endian-via-mach_)).

Each chapter in [Part II](architecture/overview.md) has a *current state* and a
*target design* section so you can see exactly what is real and what is planned.
Code samples for APIs that do not exist yet are marked **planned**.

## How this book is organised

- **Part I — InnoDB concepts** explains the storage engine itself, independent of
  this implementation.
- **Part II — Architecture** maps those concepts onto the crate's modules.
- **Part III — On-disk format** walks through the bytes.
- **Part IV — API** describes the Rust API, the C ABI and error codes.
- **Part V — Contributing** covers workflow, testing, conformance and the coding
  rules that keep the rewrite honest.

## Licensing note

Embedded InnoDB is GPL-licensed C code. This crate is an independent
re-implementation: contributors may *read* the original to understand behaviour
and formats, but must express it in their own words and code rather than copying
source.
