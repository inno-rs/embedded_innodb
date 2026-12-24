# Format overview

This part walks through the Embedded InnoDB 1.0.6 on-disk format narratively, with
byte diagrams. It is meant to build intuition. The **authoritative**, exhaustive
field-by-field tables — and the record of which formats this port supports — are
in
[`docs/compat/ON_DISK.md`](https://github.com/inno-rs/embedded_innodb/blob/main/docs/compat/ON_DISK.md).
If the two ever disagree, `ON_DISK.md` (and ultimately the 1.0.6 behaviour) wins;
please file an issue.

## Ground rules

- **Page size** is 16 KiB (`UNIV_PAGE_SIZE = 16384`).
- **All multi-byte integers are big-endian.** This is the single most common
  compatibility bug; always use `mach_read_from_n` / `mach_write_to_n`.
- **Offsets in diagrams** are byte offsets from the start of the page (or of the
  structure, where stated). Lengths are in bytes.
- A **file address** (`fil_addr_t`) is 6 bytes: page number (4) + byte offset
  within the page (2). The tablespace is implied by context. A null address has
  page number `0xFFFFFFFF` (`FIL_NULL`).

## The files

```text
ibdata1 [ibdata2 ...]     system tablespace (space 0): pages 0..N across files
dbname/table.ibd          optional per-table tablespace (space id > 0)
ib_logfile0, ib_logfile1  redo log group, used circularly
```

## Fixed pages of the system tablespace

| Page | Type | Contents |
|---|---|---|
| 0 | `FSP_HDR` | FSP header + extent descriptors for the first 16384 pages |
| 1 | `IBUF_BITMAP` | insert buffer bitmap |
| 2 | `INODE` | first segment inode page |
| 3 | `SYS` | insert buffer header |
| 4 | `INDEX` | insert buffer tree root |
| 5 | `TRX_SYS` | transaction system header (rollback segment slots, doublewrite info) |
| 7 | `SYS` | data dictionary header |

Other system structures — the first rollback segment, the root pages of the
`SYS_*` dictionary tables, the two doublewrite extents — are allocated during
database creation and found through pointers in the pages above.

Per-table `.ibd` tablespaces start with the same page 0 (FSP header), page 1
(insert buffer bitmap) and page 2 (inode page), followed by the table's index
root pages.
