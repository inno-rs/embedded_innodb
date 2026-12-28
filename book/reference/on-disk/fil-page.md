# FIL header and trailer

Every page starts with a 38-byte FIL header and ends with an 8-byte FIL trailer.

```text
 offset  len  field
 ------  ---  ------------------------------------------------------------
      0    4  FIL_PAGE_SPACE_OR_CHKSUM   "new formula" checksum (see below)
      4    4  FIL_PAGE_OFFSET            this page's number within the space
      8    4  FIL_PAGE_PREV              previous page on the same level / list
     12    4  FIL_PAGE_NEXT              next page on the same level / list
     16    8  FIL_PAGE_LSN               LSN of the newest change to this page
     24    2  FIL_PAGE_TYPE              page type (table below)
     26    8  FIL_PAGE_FILE_FLUSH_LSN    page 0 of space 0 only: LSN up to which
                                         the file was flushed at clean shutdown
     34    4  FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID   space id
     38       FIL_PAGE_DATA              page body starts here
   ...
  16376    4  old-formula checksum       (FIL_PAGE_END_LSN_OLD_CHKSUM)
  16380    4  low 32 bits of FIL_PAGE_LSN
```

```text
 0       4       8       12      16              24  26              34      38
 +-------+-------+-------+-------+---------------+---+---------------+-------+
 | csum  | page  | prev  | next  |      LSN      |typ| flush LSN     | space |
 +-------+-------+-------+-------+---------------+---+---------------+-------+
                               ... page body ...
                                                 16376   16380   16384
                                                 +-------+-------+
                                                 |oldcsum|LSN lo |
                                                 +-------+-------+
```

`FIL_PAGE_PREV`/`NEXT` are `FIL_NULL` (`0xFFFFFFFF`) when unused.

## Page types

| Value | Name | Use |
|---|---|---|
| 0 | `FIL_PAGE_TYPE_ALLOCATED` | freshly allocated, not yet typed |
| 2 | `FIL_PAGE_UNDO_LOG` | undo log page |
| 3 | `FIL_PAGE_INODE` | segment inode page |
| 4 | `FIL_PAGE_IBUF_FREE_LIST` | insert buffer free list |
| 5 | `FIL_PAGE_IBUF_BITMAP` | insert buffer bitmap |
| 6 | `FIL_PAGE_TYPE_SYS` | system page |
| 7 | `FIL_PAGE_TYPE_TRX_SYS` | transaction system header |
| 8 | `FIL_PAGE_TYPE_FSP_HDR` | file space header (page 0) |
| 9 | `FIL_PAGE_TYPE_XDES` | extent descriptor page |
| 10 | `FIL_PAGE_TYPE_BLOB` | uncompressed BLOB page |
| 11, 12 | `ZBLOB`, `ZBLOB2` | compressed BLOB pages |
| 17855 | `FIL_PAGE_INDEX` | B+tree node |

## Checksums

1.0.6 stores two checksums, both computed with InnoDB's `ut_fold_binary`
folding function (not CRC32) and truncated to 32 bits:

- **New formula** (stored at offset 0): fold of bytes `[4, 26)` (page number
  through page type, skipping the checksum itself and the flush-LSN field) plus
  fold of bytes `[38, 16376)` (the whole body, excluding the trailer).
- **Old formula** (stored at offset 16376): fold of bytes `[0, 26)`.

The new checksum must be computed first, because the old one covers offset 0.

A page is considered corrupt if the LSN low word in the trailer does not match
the low 32 bits of `FIL_PAGE_LSN` (a torn write), or if either stored checksum is
neither the computed value nor the magic `BUF_NO_CHECKSUM_MAGIC` (`0xDEADBEEF`,
written when checksums are disabled). Older versions stored other values in these
fields, so a few legacy values are also accepted; see `ON_DISK.md`.

## Where this crate stands

`fil0types.rs` has the offsets. `buf_flush_init_for_writing` in
`buf0checksum.rs` writes the LSN and both 1.0.6 checksums, big-endian. The
flusher does this for up to 8 pages at the same time
(`buf_flush_init_for_writing_all`), which takes much less time. It does it on
the copy of the page that goes to the doublewrite buffer and to the data file,
never on the frame in the [buffer pool](../architecture/buf.md). For a
compressed page it calls `buf_flush_init_for_writing_zip` in `buf0zip.rs`.
