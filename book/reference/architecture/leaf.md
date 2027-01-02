# Leaf layers: mach, ut, fut, data, rem

These layers are mostly pure functions over byte slices and small value types. They
have good unit-test coverage, and they don't own pages or latches.

## `mach` — byte encoding

`src/mach/mach0data.rs` provides `mach_read_from_{1,2,3,4,8}` and
`mach_write_to_{1,2,3,4,8}` over slices, plus InnoDB's **compressed integer**
encoding (1 to 5 bytes for a 32-bit value, used in redo records and undo records),
the "dulint compressed" 64-bit form (compressed high half + 4-byte low half) and
the "much compressed" 64-bit form. Everything is big-endian, as on disk. The
encoders are byte-identical to 1.0.6 (no MySQL 8.0 "extended" forms), and the
`mach_*parse*` decoders are bounds-checked: they return `None` on truncated
input and mirror the reference on non-canonical input.
All on-disk integer access must go through these helpers or the header structs — see the
[coding guidelines](../contributing/guidelines.md#big-endian-via-mach_).

## `ut` — utilities

`ut0byte`, `ut0math` (alignment, power-of-two helpers), `ut0rnd` (folding/hash
helpers and pseudo-random numbers), `ut0fold` (the fold of a page in less
time, see [its page](../on-disk/fil-page.md#the-same-checksum-in-less-time)), `ut0dbg` (the `ut_a!`/`ut_ad!` assertion macros, mirroring InnoDB's
always-on and debug-only assertions), `ut0ut` (time helpers), `ut0hash` (a fast hash
for maps whose keys are ids), and two modules for tests: `ut0probe` (events that the simulation records) and `ut0sync` (locks that
Shuttle can replace).

The fold functions (`ut_fold_ulint_pair`, `ut_fold_binary`, `ut_fold_string`,
`ut_fold_dulint`) are the 1.0.6 ones bit for bit, computed in wrapping `u32`
(the low 32 bits of the reference's 64-bit `ulint` result). Their values reach
the disk through the page checksums (see
[FIL header and trailer](../on-disk/fil-page.md#checksums)) and the redo
checkpoint checksums.

## `fut` — file-based lists

`src/fut/fut0lst.rs` implements the on-page doubly linked lists (base nodes and
nodes) used by `fsp`, `trx` and `ibuf`: add first/last, insert after/before,
remove, cut or truncate the end, and length bookkeeping. The functions are async
and work on any `FilePages` (`src/fut/fut0fut.rs`), which a mini-transaction
implements. All fields are big-endian, and every write is logged as in 1.0.6
(`MLOG_4BYTES`/`MLOG_2BYTES`).

## `data` — typed tuples

`src/data/` defines `DTuple` and `DField` (logical rows) and `DType` (main type,
precise type, length, flags), mirroring `data0data`/`data0type`. Tuples are what
the row layer builds from API calls and what the B+tree searches for.

## `rem` — physical records

`src/rem/rem0rec.rs` reads and writes records inside a page: the extra header
bits, next pointer, field offsets, field data, SQL NULL handling, record size and
conversion from tuples. `src/rem/rem0cmp.rs` compares tuples with records and
records with records, type-aware.

Both formats are supported, **redundant** (old-style, 6 extra bytes) and
**compact**. A record is a byte slice, normally the page frame, and the offset of
the record's origin in it. The slice borrows from the page guard, so a record can
never outlive the latch protecting its page. `rec_get_offsets` parses a record with
its index definition (`IndexDef`) and checks all bounds. In a record without SQL NULL,
a field ends behind the fixed lengths and the variable lengths up to it. So the index
definition of a table notes the sums of the fixed lengths (`FixedLens`), and only the
fields of variable length are looked at one by one. 1.0.6 looks at every field. A
record with SQL NULL and a node pointer are still read that way here, too, and test
builds read each other record both ways and compare.

`src/rem/rem0key.rs` encodes key columns so that they can be compared as plain
bytes; see [Normalized keys](normalized-keys.md).
