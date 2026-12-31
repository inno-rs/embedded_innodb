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

### The same checksum in less time

The fold goes from byte to byte, and each step needs the result of the one before. So the
CPU mostly waits, although it could do several such calculations at once. 1.0.6 does it
this way. This engine has two faster ways for the long part, bytes `[38, 16376)`. Both give
the same value, because the file format prescribes it.

**Several pages side by side.** Different pages don't need each other's results. The flusher
writes many pages, and folds up to 8 of them together.

**One page in 256 pieces.** A page that was read is alone. Here the page itself is cut into
pieces of 63 bytes. A piece can't simply begin, because the state at its start is the result
of the piece before. But one bit of the state at a time, from the lowest up, this is
possible:

1. In a sum, a bit of the result depends on the same bit of both numbers and on the carry
   from the lower bits. The shift by 8 also brings only lower bits. So a byte either turns
   bit `k` of the state over or leaves it, and which of the two depends only on the byte and
   on the *lower* bits of the state.
2. If the lower bits are known before every byte, it is therefore known for all bytes at
   once which of them turn bit `k` over.
3. A piece turns the bit over if the number of these bytes in it is odd. This doesn't depend
   on the state at the start of the piece.
4. The first piece begins with a known state. From there, the 256 answers one after the
   other give bit `k` at the start of each piece, and so before every byte. Then bit `k + 1`
   can follow.

One bit for each of the 256 pieces fills a register of 256 bits. After bit 31, the state at
the end of the last piece is the checksum. Nothing in it is a guess that would have to be
corrected later. The 210 bytes that are left over come first, byte by byte.

The second way needs a CPU with AVX2, which the engine finds out while it runs. Without it,
a single page is folded byte by byte. A debug build does this too, because without
optimisation the instructions for registers are slow. The tests compare both ways with the
plain function.

## Where this crate stands

`fil0types.rs` has the offsets. `buf_flush_init_for_writing` in
`buf0checksum.rs` writes the LSN and both 1.0.6 checksums, big-endian. The
flusher does this for up to 8 pages at the same time
(`buf_flush_init_for_writing_all`), which takes much less time. The faster way
for a single page is in `ut0fold.rs`. The flusher does it on
the copy of the page that goes to the doublewrite buffer and to the data file,
never on the frame in the [buffer pool](../architecture/buf.md). For a
compressed page it calls `buf_flush_init_for_writing_zip` in `buf0zip.rs`.
