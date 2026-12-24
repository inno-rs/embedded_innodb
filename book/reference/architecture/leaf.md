# Leaf layers: mach, ut, fut, data, rem

These are the layers the plan keeps. They are mostly pure functions over byte
slices and small value types, they have good unit-test coverage, and they don't
own pages or latches.

## `mach` — byte encoding

`src/mach/mach0data.rs` provides `mach_read_from_{1,2,3,4,8}` and
`mach_write_to_{1,2,3,4,8}` over slices, plus InnoDB's **compressed integer**
encoding (1 to 5 bytes for a 32-bit value, used in redo records and undo records),
the "dulint compressed" 64-bit form (compressed high half + 4-byte low half) and
the "much compressed" 64-bit form. Everything is big-endian, as on disk. The
encoders are byte-identical to 1.0.6 (no MySQL 8.0 "extended" forms), and the
`mach_*parse*` decoders are bounds-checked: they return `None` on truncated
input and mirror the reference on non-canonical input.
All on-disk integer access must go through these helpers — see the
[coding guidelines](../contributing/guidelines.md#big-endian-via-mach_).

## `ut` — utilities

`ut0byte`, `ut0math` (alignment, power-of-two helpers), `ut0rnd` (folding/hash
helpers and pseudo-random numbers), `ut0dbg` (the `ut_a!`/`ut_ad!` assertion macros, mirroring InnoDB's
always-on and debug-only assertions) and `ut0ut` (time helpers).

The fold functions (`ut_fold_ulint_pair`, `ut_fold_binary`, `ut_fold_string`,
`ut_fold_dulint`) are the 1.0.6 ones bit for bit, computed in wrapping `u32`
(the low 32 bits of the reference's 64-bit `ulint` result). Their values reach
the disk through the page checksums (see
[FIL header and trailer](../on-disk/fil-page.md#checksums)) and the redo
checkpoint checksums.

## `fut` — file-based lists

`src/fut/fut0lst.rs` implements the on-page doubly linked lists (base nodes and
nodes) used by `fsp` and `trx`: add first/last, insert after, remove, and
length bookkeeping. The *logic* is sound and reused; the byte order of node
fields must be switched to `mach` big-endian and the mutations must emit redo
(`MLOG_4BYTES`/`MLOG_2BYTES`) through the owning mtr.

## `data` — typed tuples

`src/data/` defines `DTuple` and `DField` (logical rows) and `DType` (main type,
precise type, length, flags), mirroring `data0data`/`data0type`. Tuples are what
the row layer builds from API calls and what the B+tree searches for.

## `rem` — physical records

`src/rem/rem0rec.rs` reads and writes records inside a page: the extra header
bits, next pointer, field offsets, field data, SQL NULL handling, record size and
conversion from tuples. `src/rem/rem0cmp.rs` compares tuples with records and
records with records, type-aware.

Current state: the implementation targets the **redundant** (old-style, 6 extra
bytes) format. `Record` wraps a raw `*mut u8` pointing at the record origin inside
a page frame. **Target:** keep the field logic, add the **compact** format, and
make `Record` borrow from a page guard (`Record<'g>`) instead of carrying a raw
pointer, so a record can never outlive the latch protecting its page.
