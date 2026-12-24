# Record format

Records are addressed by their **origin**. Header bytes are at negative offsets
from the origin, field data at positive offsets. See
[Records](../concepts/records.md) for concepts.

## Redundant (old-style) records

```text
  ... | off[n-1] | ... | off[1] | off[0] | 6 extra bytes | field 0 | field 1 | ...
                                                         ^ origin
```

The 6 extra bytes, read as bits from `origin - 6` to `origin - 1`:

```text
 origin-6           origin-5 .. origin-4             origin-3     origin-2..-1
 +--------+--------+--------------+----------------+--------+   +-------------+
 | info 4 |owned 4 | heap_no 13   | n_fields 10    |1byte 1 |   | next 16     |
 +--------+--------+--------------+----------------+--------+   +-------------+
```

- **info bits**: `0x20` deleted flag, `0x10` min-rec flag.
- **heap_no**: 13 bits; **n_fields**: 10 bits.
- **1byte flag**: 1 if field end offsets are 1 byte each, 0 if 2 bytes each.
- **next**: absolute page offset of the next record's origin (0 = none).

Field end offsets are stored in reverse order immediately before the extra
bytes: `off[0]` is nearest the header. Each is the end offset of field *i*
relative to the origin.

- 1-byte form: bit 7 = SQL NULL, bits 0–6 = end offset.
- 2-byte form: bit 15 = SQL NULL, bit 14 = field stored externally, bits 0–13 =
  end offset.

A NULL fixed-length field still occupies its length (filled with zeros); a NULL
variable-length field occupies zero bytes.

## Compact (new-style) records

```text
  ... | var lens (reverse) | null bitmap | 5 extra bytes | field 0 | field 1 | ...
                                                        ^ origin
```

The 5 extra bytes:

```text
 origin-5           origin-4 .. origin-3      origin-2 .. origin-1
 +--------+--------+-------------+--------+   +--------------------+
 | info 4 |owned 4 | heap_no 13  |status 3|   | next 16 (relative) |
 +--------+--------+-------------+--------+   +--------------------+
```

- **status**: 0 ordinary (leaf), 1 node pointer, 2 infimum, 3 supremum.
- **next**: offset of the next record's origin *relative* to this one, modulo the
  page size.
- **null bitmap**: one bit per *nullable* column, stored in bytes growing
  downward, LSB first; absent if no column is nullable.
- **variable lengths**: one entry per non-NULL variable-length column, in reverse
  column order; 1 byte if the length is < 128 or the column's max length is
  ≤ 255, otherwise 2 bytes with bit 15 set as a marker and bit 14 = external.

Fixed-length and NULL columns have no length entry. The compact format is
selected per table (`SYS_TABLES.N_COLS` has its high bit set) and per page
(`PAGE_N_HEAP` bit 15).

## Clustered index leaf records

Field order: primary key columns, `DB_TRX_ID` (6), `DB_ROLL_PTR` (7), then the
remaining columns in table order. Node pointer records on non-leaf pages contain
the key prefix (`n_uniq` fields) followed by a 4-byte child page number.

## Column encoding

- Integers: big-endian. As in 1.0.6, the top bit of **unsigned** integers is
  flipped (`x ^ 0x80..`) and signed ones are stored as they are. Compared byte
  by byte, -1 therefore sorts after 1, and unsigned values from the middle of
  the range up sort before 0.
- Floats/doubles: IEEE 754 stored **little-endian** regardless of host — the
  one deliberate exception to the big-endian rule — and compared as numbers.
- `CHAR`/`VARCHAR`/`BINARY`/`BLOB`: raw bytes; `CHAR` is space-padded in the
  redundant format.
- `DB_ROLL_PTR` (7 bytes): `is_insert` (1 bit) | rollback segment id (7 bits) |
  page number (4 bytes) | offset (2 bytes).

## Externally stored fields

When a column is stored off-page, the record keeps a 768-byte local prefix (in
the redundant/compact formats) followed by a 20-byte reference: space id (4),
page number (4), offset (4), and an 8-byte length whose top bits carry owner and
inherited flags. The BLOB pages form a chain via a next-page field in each
page's BLOB header.
