# Embedded InnoDB 1.0.6 on-disk format reference

Target: byte compatibility with Embedded InnoDB 1.0.6 (1.0.6.6750) for indexes with typed keys.
Reference source: `nextgres/oss-embedded-innodb` @ `20f627d05773b6fdc7eb25059882e10e96dc6525` (GPLv2).
All citations are `path:line` relative to the reference root. Offsets are decimal unless prefixed `0x`.
Values marked *(derived)* are computed from the cited constants. They are not literal in the source.

**Which files this covers.** Files written by 1.0.6 can be opened, and their
indexes stay in the format described here. Indexes created with the default
settings hold normalised keys instead
([`normalized-keys.md`](../design/normalized-keys.md)), and 1.0.6 cannot read
them. `INNODB_KEY_FORMAT=typed` creates new indexes in the format described here.
With `INNODB_ROLLBACK_SEGMENTS=1` as well, a new database has the same pages as one of 1.0.6.

---

## 1. Conventions

| Item | Value | Cite |
|---|---|---|
| Byte order | Big-endian for every `mach_write_to_N` (N=1,2,3,4,6,7,8). Example: `mach_write_to_4` writes `b[0]=n>>24 … b[3]=n`. | `include/mach0data.ic:161` |
| 8-byte ints | `mach_write_to_8(dulint)` / `mach_write_ull(ib_uint64_t)` write the high 4 bytes, then the low 4 bytes (BE). | `include/mach0data.ic:284,300` |
| Floats/doubles | **Little-endian** (`mach_float_ptr_write`, `mach_double_ptr_write`; on BE hosts the bytes are swapped to LE). | `include/mach0data.ic:580-665` |
| Page size | `UNIV_PAGE_SIZE = 1<<14 = 16384`. The page size is fixed at compile time. | `include/univ.i:242,244` |
| `FIL_NULL` | `ULINT32_UNDEFINED = 0xFFFFFFFF` | `include/fil0fil.h:47`, `include/univ.i:317` |
| `UNIV_SQL_NULL` | `0xFFFFFFFF` (32-bit, **not** `usize::MAX`). `UNIV_EXTERN_STORAGE_FIELD = UNIV_SQL_NULL - UNIV_PAGE_SIZE`. | `include/univ.i:345,352` |
| LSN type | **`ib_uint64_t` (u64)**. Trx ids, row ids, table/index ids, undo numbers and roll pointers are still `dulint` {high u32, low u32}. On disk the two are identical (8-byte BE), but they differ in the compressed encodings (see below). | `include/univ.i:284-287`, `include/log0log.ic:216` |
| `OS_FILE_LOG_BLOCK_SIZE` | 512 | `include/os0file.h:109` |

**Compressed ulint** (`mach_write_compressed`, `include/mach0data.ic:202`). 1.0.6 has **no** "extended" 0xF8/0xFC/0xFE forms (those are MySQL 8.0).

| Value range | Bytes | Encoding |
|---|---|---|
| `< 0x80` | 1 | `n` |
| `< 0x4000` | 2 | `n \| 0x8000` |
| `< 0x200000` | 3 | `n \| 0xC00000` |
| `< 0x10000000` | 4 | `n \| 0xE0000000` |
| otherwise (incl. `0xFFFFFFFF`) | 5 | `0xF0` + 4-byte BE `n` |

- **dulint compressed** (`mach_dulint_write_compressed`, `include/mach0data.ic:429`): compressed(high) followed by 4-byte BE low. Size is 5 to 9 bytes. Used by MLOG_8BYTES and by undo trx_id/roll_ptr.
- **dulint much-compressed** (`mach_dulint_write_much_compressed`, `include/mach0data.ic:485`): if high==0, compressed(low) only. Otherwise `0xFF`, compressed(high), compressed(low). Used by undo_no and table_id in undo records.

**fil_addr_t** (6 bytes): `FIL_ADDR_PAGE=0` (u32 page no), `FIL_ADDR_BYTE=4` (u16 byte offset). See `include/fil0fil.h:55-58`.

**List base node** (16 bytes, `FLST_BASE_NODE_SIZE`, `include/fut0lst.h:43`): `FLST_LEN=0` (u32), `FLST_FIRST=4` (fil_addr), `FLST_LAST=10` (fil_addr). See `include/fut0lst.ic:39-42`.
**List node** (12 bytes, `FLST_NODE_SIZE`, `include/fut0lst.h:46`): `FLST_PREV=0`, `FLST_NEXT=6`. See `include/fut0lst.ic:31-34`. An empty list has `LEN=0` and FIRST/LAST = `{FIL_NULL, 0}`.

---

## 2. FIL page header (38 bytes) and trailer (8 bytes)

| Off | Size | Name | Meaning | Cite |
|---|---|---|---|---|
| 0 | 4 | `FIL_PAGE_SPACE_OR_CHKSUM` | New-formula checksum (or `BUF_NO_CHECKSUM_MAGIC`; 0 in ancient files) | `include/fil0fil.h:74` |
| 4 | 4 | `FIL_PAGE_OFFSET` | page number | `:78` |
| 8 | 4 | `FIL_PAGE_PREV` | prev page at same B-tree level, else `FIL_NULL` | `:79` |
| 12 | 4 | `FIL_PAGE_NEXT` | next page, else `FIL_NULL` | `:86` |
| 16 | 8 | `FIL_PAGE_LSN` | newest modification LSN (u64 BE) | `:96` |
| 24 | 2 | `FIL_PAGE_TYPE` | page type (table below) | `:98` |
| 26 | 8 | `FIL_PAGE_FILE_FLUSH_LSN` | only on page 0 of each ibdata file. Written outside the buffer pool at shutdown. Zeroed on all other page writes. | `:113`; `fil/fil0fil.c:1746`; `buf/buf0buf.c:3238` |
| 34 | 4 | `FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID` | space id | `:118`; set in `fsp/fsp0fsp.c:881` |
| 38 | – | `FIL_PAGE_DATA` | start of body | `:120` |
| -8 | 4 | trailer[0..4] | old-formula checksum (`FIL_PAGE_END_LSN_OLD_CHKSUM=8`) | `:123` |
| -4 | 4 | trailer[4..8] | low 4 bytes of `FIL_PAGE_LSN` | `buf/buf0flu.c:725` |

`buf_page_create` initializes PREV and NEXT to `0xFFFFFFFF` and TYPE to `ALLOCATED`, and zeroes FLUSH_LSN (`buf/buf0buf.c:3227-3238`). `fsp_init_file_page_low` writes OFFSET and SPACE_ID and zeroes LSN and the trailer (`fsp/fsp0fsp.c:874-884`); it does **not** clear the rest of the frame (`UNIV_MEM_INVALID` only marks it for Valgrind), so the body keeps whatever the buffer frame held. In a fresh database that is zeros; the Rust `MemSpaces` behaves the same (zero frames, a re-created page keeps its contents).

**Page types** (`include/fil0fil.h:131-144`): `ALLOCATED=0`, `UNDO_LOG=2`, `INODE=3`, `IBUF_FREE_LIST=4`, `IBUF_BITMAP=5`, `TYPE_SYS=6`, `TYPE_TRX_SYS=7`, `TYPE_FSP_HDR=8`, `TYPE_XDES=9`, `TYPE_BLOB=10`, `TYPE_ZBLOB=11`, `TYPE_ZBLOB2=12`, `INDEX=17855 (0x45BF)`.

### Checksums (uncompressed pages)

`ut_fold_ulint_pair(n1,n2) = (((n1 ^ n2 ^ 1653893711) << 8) + n1) ^ 1463735687) + n2` (`include/ut0rnd.ic:26-27,170`).
`ut_fold_binary(p,len)`: `fold=0; for each byte b: fold = ut_fold_ulint_pair(fold, b)` (`include/ut0rnd.ic:213`). `ulint` is 64-bit on LP64, but the low 32 bits never depend on the high bits (only `<<`, `+` and `^` are used), so wrapping u32 arithmetic gives the same result.

| Checksum | Formula | Stored at | Cite |
|---|---|---|---|
| new (`buf_calc_page_new_checksum`) | `(fold_binary(page[4..26]) + fold_binary(page[38..16376])) & 0xFFFFFFFF`. Excludes bytes 0-3 (checksum), 26-37 (FLUSH_LSN and SPACE_ID) and the last 8 bytes. | offset 0 | `buf/buf0buf.c:317-339` |
| old (`buf_calc_page_old_checksum`) | `fold_binary(page[0..26]) & 0xFFFFFFFF`. Its input includes the new checksum, so the new checksum must be stored first. | offset 16376 (trailer first 4 bytes) | `buf/buf0buf.c:351-362` |

Write order (`buf_flush_init_for_writing`, `buf/buf0flu.c:650,710-726`):
1. LSN goes to 16 (8 bytes) and to 16376 (8 bytes).
2. new checksum (or `BUF_NO_CHECKSUM_MAGIC` if `srv_use_checksums` is off) goes to 0.
3. old checksum (or magic) goes to 16376 and overwrites the high LSN half.

`BUF_NO_CHECKSUM_MAGIC = 0xDEADBEEF` (`include/buf0buf.h:75`).

**Validation** (`buf_page_is_corrupted`, `buf/buf0buf.c:369-466`). The page is corrupt if any of these holds:
- uncompressed page, and `page[20..24] != page[16380..16384]` (low LSN halves differ);
- checksums are on, and `old = rd4(16376)` is not one of {`rd4(16)` (LSN high, for very old files), `0xDEADBEEF`, old_checksum};
- checksums are on, and `new = rd4(0)` is not one of {0, `0xDEADBEEF`, new_checksum}.

Separately, a page LSN greater than the current log LSN produces a warning only (`:381-406`).

**Compressed (zip) pages**: `WITH_ZIP` is enabled by default (`CMakeLists.txt:282-283`, `configure.in:489`). A zip page checksum is `adler32` over `[4..16) ++ [24..26) ++ [34..zip_size)` (`page/page0zip.c:4693-4712`), stored at offset 0. Zip pages have no old checksum and no LSN trailer check. Zip is only used for `DICT_TF_FORMAT_ZIP` tables with nonzero `DICT_TF_ZSSIZE`.

**Compressed page codec** (`src/page/page0zip*.rs`, a port of `page/page0zip.c` without `page_zip_reorganize`): the page is the uncompressed header (`PAGE_DATA` = 94 bytes), a zlib stream (window bits 14, memory level 9, default level and strategy) of the field descriptions (`Z_FULL_FLUSH`), the record heap without the 5 fixed extra bytes and without infimum and supremum, then the modification log (`m_start..m_end`, 0-terminated), free space, and backwards from the end: the dense directory (2 bytes per record, `0x4000` owned, `0x8000` deleted), the uncompressed columns (`DB_TRX_ID`+`DB_ROLL_PTR`, 13 bytes per record of a clustered leaf, or the 4-byte child page number of a node pointer) and the BLOB pointers (20 bytes each). Byte identity with C depends on linking the same zlib (both link `libz-sys`); `harness/tests/c_oracle_zip.rs` decompresses every index page of C-written compressed tables at 1K to 16K and checks our decompression, our recompression and the `MLOG_ZIP_*` records against C byte for byte. The buffer pool decompresses compressed index pages on read (`buf0zip::buf_zip_decompress`). The page layer maintains compressed pages (`page_create_zip`, `page_cur_insert_rec_zip`, `page_cur_delete_rec`, the record list copies, moves and deletes, directory slots and header fields with a `page_zip`, `page_zip_reorganize` in `src/page/page0page.rs`), and crash recovery applies every redo record type to them; `harness/tests/c_oracle_zip_redo.rs` replays the C library's log onto its compressed pages and reproduces its pages byte for byte (all but `FIL_PAGE_LSN`, which 1.0.6 also stamps on pages an mtr latched without logging a change). The B-tree uses them in compressed tablespaces (`btr_create_index`, splits, root raises, merges, reorganizations, inserts, updates, delete marks and deletes take the 1.0.6 zip paths); `harness/tests/btr_oracle_zip.rs` builds the same trees as the C library at 1K to 16K (identical shapes) and has the C library decompress and recompress our pages to the same bytes. Compressed BLOB pages are not yet written from the record side. The insert buffer buffers inserts into compressed secondary index leaves as 1.0.6 (free bits in `zip_size / 32` units, `ibuf_index_page_calc_free_zip`, merges through `page_cur_tuple_insert` with the `page_zip`); `harness/tests/c_oracle_ibuf_zip.rs` merges the C library's buffered entries into its 1K/4K/8K compressed pages and ours with the C library, byte-identical both ways (all but the LSN and checksum fields and the merge-order header fields of `c_oracle_ibuf`).

---

## 3. File space management (FSP)

`FSP_EXTENT_SIZE = 1<<(20-14) = 64` pages (`include/fsp0types.h:45`).

**Space header** at `FSP_HEADER_OFFSET = FIL_PAGE_DATA = 38` on page 0 (`fsp/fsp0fsp.c:55-110`). Offsets below are relative to 38.

| Off | Abs | Size | Name | Meaning |
|---|---|---|---|---|
| 0 | 38 | 4 | `FSP_SPACE_ID` | |
| 4 | 42 | 4 | `FSP_NOT_USED` | 0 |
| 8 | 46 | 4 | `FSP_SIZE` | size in pages |
| 12 | 50 | 4 | `FSP_FREE_LIMIT` | first page not yet initialized into the free lists |
| 16 | 54 | 4 | `FSP_SPACE_FLAGS` | `table->flags & ~DICT_TF_COMPACT`, i.e. 0 for REDUNDANT/COMPACT (`fsp/fsp0fsp.c:946-950`) |
| 20 | 58 | 4 | `FSP_FRAG_N_USED` | used pages in FREE_FRAG extents |
| 24 | 62 | 16 | `FSP_FREE` | base: free extents |
| 40 | 78 | 16 | `FSP_FREE_FRAG` | base |
| 56 | 94 | 16 | `FSP_FULL_FRAG` | base |
| 72 | 110 | 8 | `FSP_SEG_ID` | next segment id. Initialized to **1** as an 8-byte dulint (`fsp/fsp0fsp.c:1010`). |
| 80 | 118 | 16 | `FSP_SEG_INODES_FULL` | base of full inode pages |
| 96 | 134 | 16 | `FSP_SEG_INODES_FREE` | base of inode pages with free slots |
| 112 | 150 | – | `FSP_HEADER_SIZE` | |

`fsp_header_init` (`fsp/fsp0fsp.c:964-1019`):
- sets the page type to `FSP_HDR` and writes the fields above;
- for space 0: `fsp_fill_free_list(FALSE)`, then `btr_create(ibuf)`;
- for other spaces: `fsp_fill_free_list(TRUE)`.

**XDES entry** (`XDES_SIZE = 24 + 16 = 40`; the array starts at `XDES_ARR_OFFSET = 150`; there are 256 entries per descriptor page; `fsp/fsp0fsp.c:202-234`):

| Off | Size | Name |
|---|---|---|
| 0 | 8 | `XDES_ID` (owning segment id, if `XDES_FSEG`) |
| 8 | 12 | `XDES_FLST_NODE` |
| 20 | 4 | `XDES_STATE`: `FREE=1`, `FREE_FRAG=2`, `FULL_FRAG=3`, `FSEG=4` |
| 24 | 16 | `XDES_BITMAP`: 2 bits/page. Bit index = `2*page_in_extent + {XDES_FREE_BIT=0, XDES_CLEAN_BIT=1}`. Byte = idx/8, bit = idx%8 (LSB first). 1 means free. `xdes_init` sets all bits to 1. |

Cites: `fsp/fsp0fsp.c:389-446,627-642`.

**Descriptor and ibuf-bitmap pages** repeat every `UNIV_PAGE_SIZE` (16384) pages, or every
`zip_size` pages in a compressed space (see "Compressed spaces" below):
- page `k*16384` is the XDES page (page 0 is FSP_HDR);
- page `k*16384 + 1` is the ibuf bitmap (`IBUF_BITMAP` type, `include/fsp0types.h:82-83`; `ibuf/ibuf0ibuf.c:728-738`).

`fsp_fill_free_list` (`fsp/fsp0fsp.c:1341-1480`) handles extents 64 at a time:
- it advances `FSP_FREE_LIMIT` by 64 per extent and adds at most `FSP_FREE_ADD=4` extents per call;
- for an extent that holds a descriptor page, it marks pages 0 and 1 used, sets the state to `FREE_FRAG`, appends the extent to `FSP_FREE_FRAG` and adds 2 to `FRAG_N_USED`;
- other extents are set to `FREE` and appended to `FSP_FREE`;
- for space 0 it also stores `free_limit/64` (in MB) in the log checkpoint (`LOG_CHECKPOINT_FSP_FREE_LIMIT`).

The ibuf bitmap body starts at `PAGE_DATA` and uses 4 bits per page: FREE(2 bits), BUFFERED, IBUF (`ibuf/ibuf0ibuf.c:29-34,214-218`).

**Segment inode page** (type `INODE`):
- list node at 38 (`FSEG_INODE_PAGE_NODE`); inodes start at `FSEG_ARR_OFFSET = 50`;
- `FSEG_INODE_SIZE = 16 + 3*16 + 32*4 = 192`;
- `FSP_SEG_INODES_PER_PAGE = (16384-50-10)/192 = 85` *(derived)*;
- cites: `fsp/fsp0fsp.c:126-168,1831,1935`.

| Off | Size | Name |
|---|---|---|
| 0 | 8 | `FSEG_ID` (0 means the slot is unused) |
| 8 | 4 | `FSEG_NOT_FULL_N_USED` |
| 12 | 16 | `FSEG_FREE` base |
| 28 | 16 | `FSEG_NOT_FULL` base |
| 44 | 16 | `FSEG_FULL` base |
| 60 | 4 | `FSEG_MAGIC_N = 97937874` |
| 64 | 128 | `FSEG_FRAG_ARR`: 32 slots × u32 page no (`FIL_NULL` means empty) |

**fseg header** (10 bytes, `include/fsp0types.h:57-61`): `FSEG_HDR_SPACE=0` (4), `FSEG_HDR_PAGE_NO=4` (4), `FSEG_HDR_OFFSET=8` (2, byte offset of the inode).

**Fixed pages in every space**:
- 0 = FSP_HDR/XDES
- 1 = ibuf bitmap
- 2 = first inode page (`FSP_FIRST_INODE_PAGE_NO`)

**System space only** (`include/fsp0types.h:82-105`):
- 3 = ibuf header (`FSP_IBUF_HEADER_PAGE_NO`)
- 4 = ibuf tree root
- 5 = trx sys
- 6 = first rseg
- 7 = dict header

The doublewrite buffer occupies pages 64-191 (section 7).

**Compressed spaces** (`zip_size = 512 << ZSSIZE`, 1 KiB to 16 KiB). The layout is the same on
pages of `zip_size` bytes, and only the first `zip_size` bytes of these pages are used. Cites:
`fsp/fsp0fsp.c`, `ibuf/ibuf0ibuf.c`, `include/fsp0fsp.h`.

- Descriptor page of `page_no` = `page_no & ~(zip_size - 1)`. There are `zip_size / 64`
  descriptors per page (`xdes_calc_descriptor_page/index`).
- `FSP_SEG_INODES_PER_PAGE(zip_size) = (zip_size - 50 - 10) / 192`: 5, 10, 21, 42 and 85 inodes
  for 1, 2, 4, 8 and 16 KiB.
- The ibuf bitmap describes `zip_size` pages. `ibuf_bitmap_page_init` zeroes `zip_size * 4 / 8`
  bytes. The bit position of a page is `(page_no % zip_size) * 4`.
- `fsp_try_extend_data_file` (single-table space) grows by an "extent" of `64 * 16384 / zip_size`
  pages: up to that size first, then by one, then by 4 once past 32. `FSP_SIZE` is rounded down
  to a megabyte, `1 MiB / zip_size` pages.
- `fsp_fill_free_list` initializes a descriptor page when `i % zip_size == 0`.
- `fsp_reserve_free_extents`: `n_free_up` loses `n_free_up / (zip_size / 64)` extents for the
  descriptor pages. Free space is reported as `(n_free - reserve) * 64 * (zip_size / 1024)` KiB.
- `fsp_init_file_page` zeroes the frame and the compressed image, then writes the page number and
  space id into both.

---

## 4. Index page

The page header starts at `PAGE_HEADER = 38` (`include/page0page.h:52-100`). Offsets are relative to 38. All pointers are page offsets.

| Off | Size | Name | Meaning |
|---|---|---|---|
| 0 | 2 | `PAGE_N_DIR_SLOTS` | |
| 2 | 2 | `PAGE_HEAP_TOP` | |
| 4 | 2 | `PAGE_N_HEAP` | bit 15 = compact flag (`0x8000`); low 15 bits = heap records incl. inf/sup |
| 6 | 2 | `PAGE_FREE` | head of the freed-record list, 0 if none |
| 8 | 2 | `PAGE_GARBAGE` | bytes in deleted records |
| 10 | 2 | `PAGE_LAST_INSERT` | 0 if none (`page_header_set_ptr(...,NULL)`) |
| 12 | 2 | `PAGE_DIRECTION` | `LEFT=1, RIGHT=2, SAME_REC=3, SAME_PAGE=4, NO_DIRECTION=5` (`:132-136`) |
| 14 | 2 | `PAGE_N_DIRECTION` | |
| 16 | 2 | `PAGE_N_RECS` | user records |
| 18 | 8 | `PAGE_MAX_TRX_ID` | dulint. Maintained on secondary-index leaves; 0 elsewhere. |
| 26 | 2 | `PAGE_LEVEL` | 0 = leaf |
| 28 | 8 | `PAGE_INDEX_ID` | dulint |
| 36 | 10 | `PAGE_BTR_SEG_LEAF` | fseg header (root page only) |
| 46 | 10 | `PAGE_BTR_SEG_TOP` | fseg header (root page only) |
| 56 | – | → `PAGE_DATA = 94` | (`38+36+2*FSEG_HEADER_SIZE`) |

**Infimum and supremum** (built by `page_create_low`, `page/page0page.c:334-476`). Bytes are *(derived)*:

| Format | Infimum origin | Supremum origin | Heap end | Data |
|---|---|---|---|---|
| COMPACT | `PAGE_NEW_INFIMUM=99` | `PAGE_NEW_SUPREMUM=112` | 120 | `"infimum\0"` (8), `"supremum"` (8) |
| REDUNDANT | `PAGE_OLD_INFIMUM=101` | `PAGE_OLD_SUPREMUM=116` | 125 | `"infimum\0"` (8), `"supremum\0"` (9) |

- COMPACT bytes 94..120: `01 00 02 00 0D "infimum\0" 01 00 0B 00 00 "supremum"`.
- REDUNDANT bytes 94..125: `08 01 00 00 03 00 74 "infimum\0" 09 01 00 08 03 00 00 "supremum\0"`.
- Each has n_owned=1. Heap_no is 0 for infimum and 1 for supremum.
- Infimum's next points to supremum; supremum's next is 0.
- On an empty page: `N_HEAP = 2` (or `0x8002` for compact), `N_DIR_SLOTS = 2`, `DIRECTION = 5`, and the area from heap top to the directory is zeroed (`:444-457`).
- `FIL_PAGE_TYPE` is set to `INDEX` (`:371`).

**Page directory**:
- located at the end of the page, before the trailer: `PAGE_DIR = 8`, and slot n is at `16384 - 8 - 2*(n+1)` (u16 record offset). Slot 0 is at 16374 (infimum); the last slot always points to supremum;
- slots are in ascending key order with the address decreasing;
- `PAGE_DIR_SLOT_MAX_N_OWNED = 8`, `MIN_N_OWNED = 4` (`include/page0page.h:148-161`);
- the infimum slot owns exactly 1; the supremum slot owns 1..8; other slots own 4..8.

**Node pointer record** (non-leaf, `PAGE_LEVEL > 0`):
- fields: the `n_unique_in_tree` key fields, then the child page number as a **4-byte BE** field of type `DATA_SYS_CHILD`, `DATA_NOT_NULL` (`dict/dict0dict.c:3944-3997`);
- the child page number is read with `mach_read_from_4(last field)` (`include/btr0btr.ic:279-296`);
- compact status is `REC_STATUS_NODE_PTR`;
- the leftmost node pointer on each non-leaf level has `REC_INFO_MIN_REC_FLAG`.

Leaf pages hold full records (clustered index) or key plus PK (secondary index).

### The prefix format (not in 1.0.6)

A second format for index pages, designed in [`page-format.md`](../design/page-format.md).
New indexes get it if the setting `page_format` is `prefix`. The default is `plain`, the
format above. 1.0.6 can't read it. The page header, the records and the heap are as above.
Only the end of the page is different:

| Offset | Size | Content |
|---|---|---|
| `16336 - K - 6*(n+1)` | 6 | slot n of the page directory. Slot 0 is infimum |
| `16336 - K` | K | the high key. `K = 0` if there is none |
| 16336 | 40 | the tail |
| 16376 | 8 | FIL trailer, as above |

**The page's own mark**: bit 14 (`0x4000`) of `PAGE_N_HEAP`, always together with bit 15
(compact). The number of heap records is in the low 14 bits then. An empty page has
`N_HEAP = 0xC002`.

**Slot** (6 bytes):

| Off | Size | Content |
|---|---|---|
| 0 | 4 | the 4 bytes of the record's key that follow the shared prefix. If the key ends sooner, zeros follow. 0 for infimum and supremum |
| 4 | 2 | the record offset, as in the 2-byte slot |

- The key is the first `n_unique_in_tree` fields of the record, which are stored back to
  back. The bytes behind it (such as `DB_TRX_ID`) are never used.
- Which records have a slot, and `n_owned`, are as in the format above.

**Tail** (40 bytes, at 16336):

| Off | Abs | Size | Content |
|---|---|---|---|
| 0 | 16336 | 32 | the shared prefix, then zeros |
| 32 | 16368 | 1 | its length `S`, 0..32 |
| 33 | 16369 | 1 | flags. Bit 0 is `UNFINISHED`: the right neighbour may lack its node pointer. The others are 0 |
| 34 | 16370 | 2 | `K`, the length of the high key |
| 36 | 16372 | 2 | the size of the record header in the high key, so where its key begins. 0 without a high key |
| 38 | 16374 | 2 | 0 |

- **Shared prefix**: all keys of user records on the page begin with it, those of deleted
  records in the free list not necessarily. The first record gives its whole key, up to 32
  bytes. An insert cuts the prefix to what the new key has in common with it, and then the
  prefixes of all slots change. A delete doesn't change it, so it can be shorter than
  possible until the page is built anew.
- **High key**: the node pointer to the right neighbour without its last field, the child
  page number. So it has the NULL bits and lengths, the 5-byte header of a compact record,
  and the key. In the header, `n_owned`, the heap number and `next` are 0. It is above all
  keys of the page and not above any key to the right. The last page of a level has none.
  It has at most `3072 - 4` bytes.

**The index's mark**: bit 32 (`DICT_PREFIX_PAGES`) of `SYS_INDEXES.TYPE`, only together with
bit 16 (`DICT_NORMALIZED`), in an uncompressed table in `COMPACT` or `DYNAMIC` format. 1.0.6
refuses such a table with `DB_UNSUPPORTED`.

**The database's mark**: the file format number in the system tablespace is raised before the
first index of this kind is created, so 1.0.6 and older versions of this engine refuse to
start. It is 2, and it stays when the last such index is dropped. (While the format was in
work it was 25. Such databases are refused.)

**Don't let 1.0.6 open such a database, not even to see it refuse. Committed rows can be
lost.** 1.0.6 checks the number before recovery, but then it shuts down in the normal way
(`srv_startup_abort`), as if its log were new. It writes checkpoint 0 into the first
checkpoint slot, an empty block over the first block of the log, and the flushed lsn into
the system tablespace. It changes no other page. As long as the log has never wrapped
around, recovery can start from the checkpoint in the second slot. Afterwards, the first
block can be in the middle of the log that is needed, and recovery ends there without an
error. This also happens after a clean shutdown, if the newest checkpoint was in the first
slot. Whoever has to try it should do so with a copy.

**Redo records**, in addition to those of [section 6](#6-redo-log):

| Type | Body |
|---|---|
| 52, create a page in this format | none, like `MLOG_COMP_PAGE_CREATE` |
| 53, set the high key and the flags | flags (u8), size of the header (u16), `K` (u16), the `K` bytes of the high key |

All other changes use the records of 1.0.6. Replay computes slots and shared prefix again.

### The truncated format (not in 1.0.6)

The prefix format, but the records leave out the first bytes of their keys, those that all keys
of the page have in common. It is designed in
[`prefix-compression.md`](../design/prefix-compression.md). New indexes get it if the setting
`page_format` is `truncated`. The page also stores its lower limit, the low key. What isn't
mentioned here is as in the prefix format.

| Offset | Size | Content |
|---|---|---|
| `16336 - K - L - 6*(n+1)` | 6 | slot n of the page directory |
| `16336 - K - L` | L | the rest of the low key, without its first `P` bytes |
| `16336 - K` | K | the high key. `K = 0` if there is none |
| 16336 | 40 | the tail |

**Tail**:

| Off | Abs | Size | Content |
|---|---|---|---|
| 0 | 16336 | 32 | the bytes that follow the first `P` bytes in the key of every record, then zeros |
| 32 | 16368 | 1 | their number `S`, 0..32 |
| 33 | 16369 | 1 | flags. Bit 0 is `UNFINISHED`. Bit 1 is `TRUNCATED`, which every page of this format has, and no page of the prefix format. Bit 2 is `LOW_UNKNOWN`: there is a low key, but the page had no room for it. The others are 0 |
| 34 | 16370 | 2 | `K`, the length of the high key |
| 36 | 16372 | 2 | `P`, the number of bytes that each record leaves out |
| 38 | 16374 | 2 | `L`, the length of the rest of the low key. 0 with `LOW_UNKNOWN` |

- **Limits**: a limit is the bytes of a key, with all its fields, but without a record header.
  So the high key differs from that of the prefix format. Every key `k` on the page has
  `low <= k < high`. `P` is at most the number of bytes that both limits have in common, and 0
  if one of them is missing. With `LOW_UNKNOWN` it needn't be 0, because the bytes are in the
  high key.
- **What is left out** is the first `P` bytes of the high key. The low key is these bytes and
  its rest. There is no low key if `P` and `L` are 0 and `LOW_UNKNOWN` isn't set.
- **Records**: the key begins with its byte `P`, which can be in the middle of a field. The
  lengths in the header are those of the whole fields. So the columns behind the key begin
  `P` bytes earlier than the header says.
- **Slots**: their 4 bytes follow the first `P + S` bytes of the key.

**The index's mark**: bit 64 (`DICT_TRUNCATED_PAGES`) of `SYS_INDEXES.TYPE`, only together with
bit 32 (`DICT_PREFIX_PAGES`), so only where the prefix format is possible. 1.0.6 and versions of
this engine that don't know the bit refuse the table with `DB_UNSUPPORTED`.

**The database's mark**: the file format number is 3, and is raised as for the prefix format.
(While the format was in work it was 26. Such databases are refused.) An engine that doesn't
know the number doesn't start, and `ib_startup` returns `DB_ERROR`:

| Version | What it says |
|---|---|
| 1.0.6 | `the system tablespace is in a file format that this version doesn't support - Dragon`. It has names for the numbers up to 25. For number 2 it says `Cheetah`. **Its refusal can destroy committed rows,** as described above |
| this engine, if it only knows the prefix format | `the system tablespace is in a file format that this version doesn't support - 3`. It changes no file |

**Redo records**, in addition to those above. Number 53 is only for the prefix format.

| Type | Body |
|---|---|
| 54, create a page in this format | none. Only the flag `TRUNCATED` is set |
| 55, set both limits and the flags | the description of the index as in a compact record, flags (u8), `P` (u16), `K` (u16), `L` (u16), the `K` bytes of the high key, the `L` bytes of the rest of the low key |

- If record 55 changes `P`, replay writes all records of the page again, in the order of their
  keys, as reorganising does.
- The record of an insert has the bytes as they are on the page, without the first `P` bytes
  of the key.

---

## 5. Records

**Info bits** (`include/rem0rec.h:39-55`): `REC_INFO_MIN_REC_FLAG = 0x10`, `REC_INFO_DELETED_FLAG = 0x20`.

**Status values** (compact only): `ORDINARY=0`, `NODE_PTR=1`, `INFIMUM=2`, `SUPREMUM=3`.

**COMPACT header**: `REC_N_NEW_EXTRA_BYTES = 5`. Offsets count backwards from the record origin (`include/rem0rec.ic:87-129`).

| Bytes before origin | Bits | Field |
|---|---|---|
| -5 | 7..4 / 3..0 | info bits / n_owned |
| -4..-3 (u16) | 15..3 / 2..0 | heap_no / status |
| -2..-1 (u16) | | next: **relative** `(next_off - this_off) mod 65536`, 0 for supremum (`include/rem0rec.ic:402-425`) |

Before the 5 header bytes (still going backwards):
1. **Null bitmap**: `ceil(n_nullable/8)` bytes. Nullable fields are numbered in order from bit 0 of the byte at `origin-6`, continuing in the bytes before it.
2. **Variable-length array**: one entry per non-null variable-length field, in field order, also going backwards.

Variable-length entries (`rem/rem0rec.c:1032-1135`):
- fixed-length fields have no entry;
- if `len < 128`, or `(col.len < 256 && mtype != DATA_BLOB)`: 1 byte `len`;
- otherwise 2 bytes: the byte nearer the origin is `0x80 | (len>>8) [| 0x40 if extern]`, and the farther byte is `len & 0xFF`;
- externally stored fields always use the 2-byte form with `0xC0`.

Node-pointer records store the 4-byte child page number without a length entry.

**REDUNDANT header**: `REC_N_OLD_EXTRA_BYTES = 6`.

| Bytes before origin | Field |
|---|---|
| -6 | info bits (high nibble) / n_owned (low nibble) |
| -5..-4 (u16) | heap_no in bits 15..3 |
| -4..-3 (u16) | n_fields in bits 10..1 (`0x7FE`) |
| -3 bit 0 | `1byte_offs` flag |
| -2..-1 | next: **absolute** page offset of the next record's origin, 0 for supremum (`include/rem0rec.ic:380`) |

Before the header is the field end-offset array, one entry per field, going backwards from `origin-7`:
- 1 byte per entry if `n_ext==0 && data_size <= 0x7F`, else 2 bytes;
- each entry is the cumulative end offset;
- SQL NULL sets `0x80` (1 byte) or `0x8000` (2 bytes);
- extern sets `0x4000` (2-byte form only);
- a NULL fixed-size field still occupies `dtype_get_sql_null_size` zero bytes.

Cites: `rem/rem0rec.c:919-1028`, `include/rem0rec.h:815-816`. Old-style records store no status bits; only `info & 0xF0` is written (`rem/rem0rec.c:955`).

**Externally stored field reference** (20 bytes; `BTR_EXTERN_FIELD_REF_SIZE`, `include/btr0types.h:44`; fields `include/btr0cur.h:728-750`):

| Off | Size | Meaning |
|---|---|---|
| 0 | 4 | space id |
| 4 | 4 | first BLOB page no |
| 8 | 4 | offset of the BLOB header on that page (= 38) |
| 12 | 8 | length of the external part. The high byte of the first 4 bytes holds flags: `0x80` = not owner, `0x40` = inherited. 0 while the column is being stored or freed. In an uncompressed tablespace, 1.0.6 has the length of the pages written so far there while it stores the column; both only read a complete one, and a rollback goes by the page number. |

For REDUNDANT/COMPACT tables (format < ZIP), the record keeps a 768-byte local prefix (`REC_MAX_INDEX_COL_LEN`) followed by the 20-byte reference (`data/data0data.c:614-619`, `include/rem0types.h:44`).

**BLOB page** (type `BLOB = 10`):
- header at 38: `BTR_BLOB_HDR_PART_LEN = 0` (4), `BTR_BLOB_HDR_NEXT_PAGE_NO = 4` (4, `FIL_NULL` on the last page);
- data starts at 46 (`btr/btr0cur.c:103-108,4140-4225`).

**Compressed BLOB pages** (types `ZBLOB = 11` for the first page, `ZBLOB2 = 12` for the others; compressed tablespaces only, `btr/btr0cur.c` `btr_store_big_rec_extern_fields`, `btr_copy_zblob_prefix`): the column is one zlib stream (`deflateInit2(Z_DEFAULT_COMPRESSION, Z_DEFLATED, 15, 7, Z_DEFAULT_STRATEGY)`, read with `inflateInit`) cut into `zip_size - 38`-byte pieces, each written with `deflate(Z_FINISH)` into bytes 38..`zip_size` of a page from the leaf segment. There is no BLOB header: `FIL_PAGE_NEXT` (12) chains the pages (`FIL_NULL` on the last), `FIL_PAGE_PREV` is `FIL_NULL`, bytes 26..34 hold a back pointer (space id, page number of the record) in memory and in the redo log but are zero on disk (the flush zeroes `FIL_PAGE_FILE_FLUSH_LSN`), and the bytes after the end of the stream are zero. The field reference's offset is 12 (`FIL_PAGE_NEXT` of the first page) and its length is the uncompressed length. Each page is logged as `MLOG_2BYTES` (type), `MLOG_4BYTES` (next, prev, the two back-pointer words) and one `MLOG_WRITE_STRING` from 26 to the end of the page; the previous page's next pointer is an `MLOG_4BYTES`. On the compressed record page the reference is written with `page_zip_write_blob_ptr` (`MLOG_ZIP_WRITE_BLOB_PTR`): after the first page (offset, page number, zero length) and after the last (the length). `src/btr/btr0blob.rs` writes, reads and frees them; `harness/tests/c_oracle_zblob.rs` checks our pages against C's byte for byte at every compressed page size.

**System columns** (`include/data0type.h:121-128`): `DB_ROW_ID` 6 bytes, `DB_TRX_ID` 6 bytes, `DB_ROLL_PTR` 7 bytes. All are BE.

Roll pointer layout (`include/trx0undo.ic:35-47`):
- byte 0 = `is_insert<<7 | rseg_id`
- bytes 1..4 = undo page no
- bytes 5..6 = offset

Clustered index field order: PK fields (or DB_ROW_ID), then DB_TRX_ID, then DB_ROLL_PTR, then the other columns.

**Column value encoding through the API** (`api/api0api.c:4194-4290`):
- `DATA_INT`: on little-endian hosts, `mach_write_int_type` byte-swaps to BE and XORs `0x80` into the MSB **iff `usign` is true**, where `usign = prtype & DATA_UNSIGNED` (`include/mach0data.ic:821-838`). On BE hosts it copies with no flip.
  - The internal SQL path (`api/api0sql.c:94-123`) passes the opposite flag (`s` = signed).
  - The comment in `rem/rem0cmp.c:139-141` says *signed* values are flipped.
  - These three disagree. **Verify against a real 1.0.6 file before relying on either.** The literal `ib_col_set_value` behaviour (x86) is: UNSIGNED → BE with MSB^0x80; signed → plain BE two's complement.
- `DATA_FLOAT` / `DATA_DOUBLE`: little-endian (raw host bytes on x86).
- `DATA_CHAR`: padded with the pad char.
- Lengths are fixed by the column definition (`len` must equal `col.len` for INT).

---

## 6. Redo log

Files are `ib_logfileN`. Each file starts with `LOG_FILE_HDR_SIZE = 2048` header bytes (`include/log0log.h:680-717`).

| Off | Size | Name | Value |
|---|---|---|---|
| 0 | 4 | `LOG_GROUP_ID` | group id (0) |
| 4 | 8 | `LOG_FILE_START_LSN` | LSN of byte 2048 of this file |
| 12 | 4 | `LOG_FILE_NO` | archived file no (0) |
| 16 | 4 | `LOG_FILE_WAS_CREATED_BY_HOT_BACKUP` | `"    "` (4 spaces) (`log/log0log.c:1160-1215`) |
| 512 | 512 | `LOG_CHECKPOINT_1` | file 0 only |
| 1536 | 512 | `LOG_CHECKPOINT_2` | file 0 only |

**Checkpoint block** (`include/log0log.h:646-677`; written in `log/log0log.c:1764-1860`):

| Off | Size | Field |
|---|---|---|
| 0 | 8 | `CHECKPOINT_NO` |
| 8 | 8 | `CHECKPOINT_LSN` |
| 16 | 4 | `CHECKPOINT_OFFSET`: byte offset of that LSN in the group (`log_group_calc_lsn_offset`) |
| 20 | 4 | `LOG_BUF_SIZE` |
| 24 | 8 | `ARCHIVED_LSN` = `0xFFFFFFFFFFFFFFFF` (`UNIV_LOG_ARCHIVE` off) |
| 32 | 256 | group array: 32 × {archived_file_no u32, archived_offset u32}, all 0 |
| 288 | 4 | `CHECKSUM_1` = `ut_fold_binary(buf[0..288])` |
| 292 | 4 | `CHECKSUM_2` = `ut_fold_binary(buf[8..292])` |
| 296 | 4 | `FSP_FREE_LIMIT`: system-space free limit in MB |
| 300 | 4 | `FSP_MAGIC_N` = 1441231243 |

The block is written to `CHECKPOINT_1` if `checkpoint_no` is even, else to `CHECKPOINT_2` (`log/log0log.c:1849`). Recovery verifies both checksums, masked to 32 bits (`log/log0recv.c:601-612`).

**Log block** (512 bytes, `include/log0log.h:607-643`):

| Off | Size | Field |
|---|---|---|
| 0 | 4 | `HDR_NO = ((lsn/512) & 0x3FFFFFFF) + 1` (`include/log0log.ic:216-220`). Bit 31 (`0x80000000`) is the flush bit, set on the first block of each write (`log/log0log.c:1482`). |
| 4 | 2 | `HDR_DATA_LEN`: bytes used incl. the 12-byte header; 512 if full |
| 6 | 2 | `FIRST_REC_GROUP`: offset of the first MTR log group starting in this block, 0 if none |
| 8 | 4 | `CHECKPOINT_NO`: low 32 bits of `log_sys->next_checkpoint_no` |
| 508 | 4 | checksum |

Checksum (`log_block_calc_checksum`, `include/log0log.ic:228-250`):

```
sum = 1; sh = 0
for i in 0..508: b = blk[i]; sum &= 0x7FFFFFFF; sum += b; sum += b << sh; sh += 1; if sh > 24: sh = 0
```

Stored BE (`log/log0log.c:1217-1221`). Recovery also accepts `checksum == hdr_no` as "old format" (`log/log0recv.c:800-815`).

**LSN to file offset** (`log/log0log.c:506-600`):
- `capacity = (file_size - 2048) * n_files`;
- `size_off(real) = real - 2048*(1 + real/file_size)`;
- `real_off(size) = size + 2048*(1 + size/(file_size - 2048))`;
- `off(lsn) = real_off((size_off(group.lsn_offset) + (lsn - group.lsn)) mod capacity)`;
- a new database starts with `group.lsn = LOG_START_LSN = 8192` and `lsn_offset = 2048` (`log/log0log.c:923-924`, `include/log0log.h:601`). So LSN 8192 maps to file 0, offset 2048.

**MLOG record header** (`mlog_write_initial_log_record_fast`, `include/mtr0log.ic:195-232`): `type` (1 byte), then `compressed(space_id)`, then `compressed(page_no)`.

How `mtr_commit` terminates a mini-transaction (`mtr/mtr0mtr.c:125-131`):
- more than one record: it appends `MLOG_MULTI_REC_END` (31);
- exactly one record: it ORs `MLOG_SINGLE_REC_FLAG` (128) into the first type byte.

| Type | Body | Cite |
|---|---|---|
| `MLOG_1BYTE/2BYTES/4BYTES` (1/2/4) | u16 page offset, then **compressed(value)** | `mtr/mtr0log.c:247-285` |
| `MLOG_8BYTES` (8) | u16 offset, then dulint-compressed value | `mtr/mtr0log.c:293-320` |
| `MLOG_WRITE_STRING` (30) | u16 offset, u16 len, bytes | `mtr/mtr0log.c:350-375` |
| `MLOG_ZIP_WRITE_NODE_PTR` (48) | u16 page offset (`>= PAGE_ZIP_START`), u16 offset on the compressed page, 4 bytes | `page/page0zip.c` `page_zip_write_node_ptr`, `page_zip_parse_write_node_ptr` |
| `MLOG_ZIP_WRITE_BLOB_PTR` (49) | u16 page offset, u16 compressed offset, 20 bytes | `page_zip_write_blob_ptr`, `page_zip_parse_write_blob_ptr` |
| `MLOG_ZIP_WRITE_HEADER` (50) | u8 offset, u8 len (nonzero, `offset + len < PAGE_DATA`), bytes | `page_zip_write_header_log`, `page_zip_parse_write_header` |
| `MLOG_ZIP_PAGE_COMPRESS` (51) | u16 size, u16 trailer size, prev (4), next (4), `size` bytes from `FIL_PAGE_TYPE`, trailer | `page_zip_compress_write_log`, `page_zip_parse_compress` |

MLOG type values (`include/mtr0mtr.h:61-188`):

| Value | Type |
|---|---|
| 1 / 2 / 4 / 8 | 1BYTE / 2BYTES / 4BYTES / 8BYTES |
| 9 | REC_INSERT |
| 10 | REC_CLUST_DELETE_MARK |
| 11 | REC_SEC_DELETE_MARK |
| 13 | REC_UPDATE_IN_PLACE |
| 14 | REC_DELETE |
| 15 | LIST_END_DELETE |
| 16 | LIST_START_DELETE |
| 17 | LIST_END_COPY_CREATED |
| 18 | PAGE_REORGANIZE |
| 19 | PAGE_CREATE |
| 20 | UNDO_INSERT |
| 21 | UNDO_ERASE_END |
| 22 | UNDO_INIT |
| 23 | UNDO_HDR_DISCARD |
| 24 | UNDO_HDR_REUSE |
| 25 | UNDO_HDR_CREATE |
| 26 | REC_MIN_MARK |
| 27 | IBUF_BITMAP_INIT |
| 28 | unused (`MLOG_FULL_PAGE` is commented out; `MLOG_LSN` exists only under `UNIV_LOG_LSN_DEBUG`) |
| 29 | INIT_FILE_PAGE |
| 30 | WRITE_STRING |
| 31 | MULTI_REC_END |
| 32 | DUMMY_RECORD |
| 33 | FILE_CREATE |
| 34 | FILE_RENAME |
| 35 | FILE_DELETE |
| 36 | COMP_REC_MIN_MARK |
| 37 | COMP_PAGE_CREATE |
| 38 | COMP_REC_INSERT |
| 39 | COMP_REC_CLUST_DELETE_MARK |
| 40 | COMP_REC_SEC_DELETE_MARK |
| 41 | COMP_REC_UPDATE_IN_PLACE |
| 42 | COMP_REC_DELETE |
| 43 | COMP_LIST_END_DELETE |
| 44 | COMP_LIST_START_DELETE |
| 45 | COMP_LIST_END_COPY_CREATED |
| 46 | COMP_PAGE_REORGANIZE |
| 47 | FILE_CREATE2 |
| 48 | ZIP_WRITE_NODE_PTR |
| 49 | ZIP_WRITE_BLOB_PTR |
| 50 | ZIP_WRITE_HEADER |
| 51 | ZIP_PAGE_COMPRESS |

`MLOG_BIGGEST_TYPE = 51`. `MLOG_FILE_FLAG_TEMP = 1`. (This engine also has types 52 and 53, for [the prefix format](#the-prefix-format-not-in-106), and 54 and 55, for [the truncated format](#the-truncated-format-not-in-106).)

Redo is not generated for pages 64..191 of space 0 (the doublewrite area) while it is being created (`include/mtr0log.ic:197-210`).

---

## 7. System tablespace contents

**Trx sys page** (page 5, type `TRX_SYS`). The header is at `TRX_SYS = 38` (`include/trx0sys.h:397-502`; `include/trx0sys.ic:37-46`; created in `trx/trx0sys.c:705-772`).

| Off (rel 38) | Size | Field |
|---|---|---|
| 0 | 8 | `TRX_SYS_TRX_ID_STORE`: initialized to 1. Rewritten every `TRX_SYS_TRX_ID_WRITE_MARGIN = 256` ids; on startup the counter is set to align_up(stored, 256) + 512 (`trx/trx0sys.c:807-818`). |
| 8 | 10 | `TRX_SYS_FSEG_HEADER` |
| 18 | 256×8 | `TRX_SYS_RSEGS`: {space u32, page u32}. Unused slots are {`0xFFFFFFFF`, `FIL_NULL`}. Slot 0 = {0, 6}. 1.0.6 never creates another one, but uses all it finds. This engine creates 64 unless `INNODB_ROLLBACK_SEGMENTS=1`. |

**Doublewrite header** at `TRX_SYS_DOUBLEWRITE = 16384-200 = 16184` (absolute):

| Off | Size | Field |
|---|---|---|
| 0 | 10 | fseg header |
| 10 | 4 | `MAGIC = 536853855` |
| 14 | 4 | `BLOCK1 = 64` |
| 18 | 4 | `BLOCK2 = 128` |
| 22 | 12 | repeat of MAGIC, BLOCK1, BLOCK2 |
| 34 | 4 | `SPACE_ID_STORED = 1783657386` |

- Each block is `FSP_EXTENT_SIZE = 64` pages, so the buffer covers pages 64..191 (`trx/trx0sys.c:231-380`).
- The doublewrite buffer is created at first startup and magic is 0 until then (`trx/trx0sys.c:741`, `srv/srv0start.c:1758-1762`).
- 1.0.6 has **no MySQL binlog/master info fields** in the trx sys page.
- **File format tag** at absolute 16368: 8 bytes, still 0 in a newly created database (the tag is only written when a table needs a newer format), written as dulint `{HIGH = 2745987765, LOW = 3645922177 + format_id}` (`include/trx0sys.h:496-502`, `trx/trx0sys.c:891-920`).

**Rollback segment header** (page 6, type `SYS` = 6 like every page `fseg_create` makes; header at 38; `include/trx0rseg.h:127-201`; `trx/trx0rseg.c:85-125`):

| Off | Size | Field |
|---|---|---|
| 0 | 4 | `MAX_SIZE`: `ULINT_MAX` is `(ulint)-2`, so `0xFFFFFFFE` is stored (verified against a C-created `ibdata1`) |
| 4 | 4 | `HISTORY_SIZE` |
| 8 | 16 | `HISTORY` base |
| 24 | 10 | `FSEG_HEADER` |
| 34 | 4096 | `UNDO_SLOTS`: `TRX_RSEG_N_SLOTS = 1024` × u32 page no, `FIL_NULL` if empty |

**Dictionary header** (page 7; `DICT_HDR = 38`; `include/dict0boot.h:95-145`; created in `dict/dict0boot.c:124-220`):

| Off | Size | Field | Init |
|---|---|---|---|
| 0 | 8 | `DICT_HDR_ROW_ID` | 10 (`DICT_HDR_FIRST_ID`) |
| 8 | 8 | `DICT_HDR_TABLE_ID` | 10 |
| 16 | 8 | `DICT_HDR_INDEX_ID` | 10 |
| 24 | 8 | `DICT_HDR_MIX_ID` | 10 (obsolete) |
| 32 | 4 | `DICT_HDR_TABLES` | root page of SYS_TABLES.CLUST_IND |
| 36 | 4 | `DICT_HDR_TABLE_IDS` | root of SYS_TABLES.ID_IND |
| 40 | 4 | `DICT_HDR_COLUMNS` | root |
| 44 | 4 | `DICT_HDR_INDEXES` | root |
| 48 | 4 | `DICT_HDR_FIELDS` | root |
| 56 | 10 | `DICT_HDR_FSEG_HEADER` | |

Id allocation:
- **Table and index ids**: `dict_hdr_get_new_id` reads the stored value, adds 1, writes it back and returns the new value, so the first user table id is 11 (`dict/dict0boot.c:69-88`).
- **Row ids**: kept in memory. The header is rewritten whenever `row_id % 256 == 0` (`DICT_HDR_ROW_ID_WRITE_MARGIN`). At boot: `row_id = align_up(stored, 256) + 256` (`include/dict0boot.ic:40-58`, `dict/dict0boot.c:253-262`).
- The system tables are REDUNDANT format (`dict_ind_redundant`).
- The ibuf index id is `DICT_IBUF_ID_MIN + space = {0xFFFFFFFF, space}` (`include/dict0boot.h:112`).

System tables (`dict/dict0boot.c:267-415`). Ids: TABLES=1, COLUMNS=2, INDEXES=3, FIELDS=4, TABLE_IDS index=5 (`include/dict0boot.h:99-104`).

| Table (id) | Columns (mtype, len) | Indexes (id) |
|---|---|---|
| SYS_TABLES (1) | NAME (BINARY), ID (BINARY), N_COLS (INT 4), TYPE (INT 4), MIX_ID (BINARY), MIX_LEN (INT 4), CLUSTER_NAME (BINARY), SPACE (INT 4) | CLUST_IND (1) on NAME, unique clustered; ID_IND (5) on ID, unique |
| SYS_COLUMNS (2) | TABLE_ID (BINARY), POS (INT 4), NAME (BINARY), MTYPE (INT 4), PRTYPE (INT 4), LEN (INT 4), PREC (INT 4) | CLUST_IND (2) on TABLE_ID, POS |
| SYS_INDEXES (3) | TABLE_ID (BINARY), ID (BINARY), NAME (BINARY), N_FIELDS (INT 4), TYPE (INT 4), SPACE (INT 4), PAGE_NO (INT 4) | CLUST_IND (3) on TABLE_ID, ID |
| SYS_FIELDS (4) | INDEX_ID (BINARY), POS (INT 4), COL_NAME (BINARY) | CLUST_IND (4) on INDEX_ID, POS |

SYS_TABLES row encoding (`dict/dict0crea.c:54-125`):
- `N_COLS = n_cols | (flags & DICT_TF_COMPACT) << 31`;
- `TYPE = DICT_TABLE_ORDINARY (1)`, unless the flags are newer than COMPACT;
- `MIX_LEN = flags >> DICT_TF2_SHIFT`.

**SYS_FOREIGN / SYS_FOREIGN_COLS are created at every startup if missing**, through internal SQL. They get ordinary ids from the dict header (`srv/srv0start.c:1765`, `dict/dict0crea.c:1262-1284`):
- `SYS_FOREIGN(ID CHAR, FOR_NAME CHAR, REF_NAME CHAR, N_COLS INT)` with ID_IND (unique clustered), FOR_IND and REF_IND;
- `SYS_FOREIGN_COLS(ID, POS, FOR_COL_NAME, REF_COL_NAME)` with ID_IND (unique clustered).

### System tablespace of a new database

`innobase_start_or_create` with a new `ibdata1:16M:autoextend` (1024 pages). Segment ids are given in order; every segment header page gets type `SYS` (6):

| Pages | Made by | Segment |
|---|---|---|
| 0 | `fsp_header_init`: FSP header and XDES of pages 0..16383 | |
| 1 | ibuf bitmap page (all zero bitmap) | |
| 2 | first inode page, created by the first `fseg_create` | |
| 3, 4 | ibuf header (fseg header at 94) and ibuf tree root (index id `0xFFFFFFFF00000000`, free list base at 38+36) | 1 |
| 5 | `trx_sysf_create`: trx sys header | 2 |
| 6 | `trx_rseg_header_create`: first rollback segment, slot 0 | 3 |
| 7 | `dict_hdr_create`: dictionary header | 4 |
| 8..12 | `btr_create` roots of SYS_TABLES (index id 1), SYS_TABLES.ID_IND (5), SYS_COLUMNS (2), SYS_INDEXES (3), SYS_FIELDS (4): a top and a leaf segment each | 5..14 |
| 13..44, 64..191 | `trx_sys_create_doublewrite_buf`: 32 fragment pages, then extents 1 and 2 (blocks 1 and 2) | 15 |
| 45 | undo log of the transaction that creates SYS_FOREIGN | 16 |
| 46..49 | roots of SYS_FOREIGN (index ids 11, 12, 13) and SYS_FOREIGN_COLS (14); the table ids are 11 and 12 | 17..24 |

Afterwards the FSP header shows: size 1024; free limit 320 (5 extents initialized; `FSP_FREE` holds extents 3 and 4); `FRAG_N_USED` 50; `FSP_SEG_ID` 25. Every page `fsp_init_file_page` initialises but that is never written stays zero apart from its FIL header (for example the doublewrite fragment pages 13..44).

The Rust code builds this with `fsp::fsp0sys::create_system_tablespace` (pages 0..44 and 64..191). The test `harness/tests/c_oracle_system_space.rs` (`c-oracle` feature) creates a database with the C library and compares both images page by page, ignoring the checksums, `FIL_PAGE_LSN` and `FIL_PAGE_FILE_FLUSH_LSN`. Before comparing, the test replays the fsp operations of the SYS_FOREIGN step. All 1024 pages are byte-identical except these documented differences:

- page 5: `TRX_SYS_TRX_ID_STORE` (C: 768, after the startup transactions);
- page 6: undo slot 0 (C: 45);
- pages 8..12 and 45: the system table records and the undo log, which need B-tree inserts and undo logging;
- pages 64..191: after the doublewrite flushes, the C blocks hold copies of other pages.

---

## 8. Undo log

**Undo page header** at `TRX_UNDO_PAGE_HDR = 38` (`include/trx0undo.h:426-452`). FIL type is `UNDO_LOG`.

| Off | Size | Field |
|---|---|---|
| 0 | 2 | `TRX_UNDO_PAGE_TYPE`: `INSERT=1`, `UPDATE=2` |
| 2 | 2 | `PAGE_START`: offset of the first record of the latest log on this page |
| 4 | 2 | `PAGE_FREE`: first free byte |
| 6 | 12 | `PAGE_NODE` (list node in the segment page list) |

**Undo segment header** at `TRX_UNDO_SEG_HDR = 56` (first page only; `include/trx0undo.h:466-482`):

| Off | Size | Field |
|---|---|---|
| 0 | 2 | `TRX_UNDO_STATE`: `ACTIVE=1`, `CACHED=2`, `TO_FREE=3`, `TO_PURGE=4`, `PREPARED=5` |
| 2 | 2 | `LAST_LOG`: offset of the last undo log header |
| 4 | 10 | `FSEG_HEADER` |
| 14 | 16 | `PAGE_LIST` base |

The segment header ends at 86 (`TRX_UNDO_SEG_HDR_SIZE = 30`), where the first undo log header starts.

**Undo log header** (`include/trx0undo.h:490-545`; written in `trx/trx0undo.c:516-595`):

| Off | Size | Field |
|---|---|---|
| 0 | 8 | `TRX_ID` |
| 8 | 8 | `TRX_NO` |
| 16 | 2 | `DEL_MARKS` (initialized to TRUE) |
| 18 | 2 | `LOG_START` |
| 20 | 1 | `XID_EXISTS` |
| 21 | 1 | `DICT_TRANS` |
| 22 | 8 | `TABLE_ID` |
| 30 | 2 | `NEXT_LOG` |
| 32 | 2 | `PREV_LOG` |
| 34 | 12 | `HISTORY_NODE` |
| 46 | – | `LOG_OLD_HDR_SIZE` |
| 46 | 4 | XA: `XA_FORMAT` |
| 50 | 4 | XA: `TRID_LEN` |
| 54 | 4 | XA: `BQUAL_LEN` |
| 58 | 128 | XA: `XID` data |

`TRX_UNDO_LOG_XA_HDR_SIZE = 186` *(derived; `XIDDATASIZE = 128`)*.

The XA space is added only if `trx->support_xa`, which the 1.0.6 embedded API never sets (`trx_create`, `trx/trx0trx.c:125,715`), so the records of a log start right after the old-style header: `LOG_START = header + 46` (132 for the first log of a segment). `trx_undo_set_state_at_prepare` still writes the XID at `header + 46` (`trx/trx0undo.c:1921-1970`).

A cached update undo segment gets a new log header at `PAGE_FREE` after the previous log (`NEXT_LOG`/`PREV_LOG` link them); a cached insert undo segment is reset to one log at offset 86 (`trx_undo_insert_header_reuse`). A record that does not fit leaves the page end filled with `0xFF` (`trx_undo_erase_page_end`).

**Undo record** (`trx/trx0rec.c:160-200,210-280,524-820`):

```
u16 next_rec_offset (absolute page offset of the following record)
u8  type_cmpl = type | cmpl_info*16 [| 128 TRX_UNDO_UPD_EXTERN]
much_compressed(undo_no)
much_compressed(table_id)
[update types only:] u8 info_bits, dulint_compressed(trx_id), dulint_compressed(roll_ptr)
for each unique key field: compressed(len) + bytes   (len = UNIV_SQL_NULL → no bytes)
[update types only:] compressed(n_updated); per field: compressed(pos), compressed(len), bytes
                     (externally stored: len + UNIV_EXTERN_STORAGE_FIELD, prefix + 20-byte ref)
[del-mark/ord-changing:] u16 total_len, then ordering fields (compressed(pos), compressed(len), bytes)
u16 start_offset_of_this_record
```

Afterwards, `PAGE_FREE` is set to the end of the record.

**History list truncation** (`trx/trx0purge.c:494-597`): purge cuts logs off the oldest
end of the history only when it meets a log whose trx number is at or past its limit, or
when it frees a segment (`TO_PURGE` and the last log of its segment). Purged logs on
cached segments therefore stay in the list (and `rseg_history_len`) until a newer log
blocks purge, and a restart purges them again. The Rust purge keeps this behavior with one
rollback segment. With several it cuts them off, or they would add up.

Record types (`include/trx0rec.h:313-330`): `INSERT_REC=11`, `UPD_EXIST_REC=12`, `UPD_DEL_REC=13`, `DEL_MARK_REC=14`, `CMPL_INFO_MULT=16`, `UPD_EXTERN=128`.

---

## 9. Single-table tablespaces (.ibd)

`fil_create_new_single_table_tablespace` (`fil/fil0fil.c:2647-2800`):
- creates `<db>/<table>.ibd` with `FIL_IBD_FILE_INITIAL_SIZE = 4` pages (`include/fil0fil.h:44`). The Rust code calls it `<db>/#ddl-<space id>.ibd` until the commit. It keeps this name while another file has the name of the table. It finds files by the space id in page 0 alone. 1.0.6 also compares the name, so it can't open such a table;
- page 0 is all zeros except `FSP_SPACE_ID`, `FSP_SPACE_FLAGS` (`fsp_header_init_fields`) and `FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID`;
- it then runs `buf_flush_init_for_writing(lsn=0)`, which writes the checksums.

`fsp_header_init(space, 4)` then runs inside the DDL mtr:
- `init_space=TRUE`, so only extent 0 is described;
- pages 0 (FSP_HDR) and 1 (ibuf bitmap) are used;
- the first inode page is allocated on demand (page 2) and the index roots follow (page 3...).

Space flags:
- 0 for REDUNDANT/COMPACT;
- for newer formats, `table->flags`, where bit 0 = COMPACT, bits 1-4 = `ZSSIZE`, bit 5 = `FORMAT` (`include/dict0mem.h:67-105`).

**Compressed .ibd** (`ZSSIZE` != 0, `zip_size = 512 << ZSSIZE`):
- the file is still created with `4 * UNIV_PAGE_SIZE` bytes;
- page 0 is written as a `zip_size`-byte image whose checksum is `page_zip_calc_checksum` (`buf_flush_init_for_writing` with a `page_zip`);
- `FSP_SIZE` is 4 (pages of `zip_size` bytes);
- every page `n` is the `zip_size` bytes at `n * zip_size`, and a reopened file's size is its byte length divided by `zip_size` (`fil_node_open_file`);
- the system tablespace (space 0) is never compressed.

The Rust code matches this. `harness/tests/c_oracle_zip_space.rs` loads .ibd files that the C library writes for 1, 2, 4, 8 and 16 KiB pages, and checks every page's checksum, the descriptor and bitmap pages, the inodes and `fsp_validate`. Pages 0, 1 and 2 of a new compressed table built by the Rust fsp, stamped with the C page's LSN, are byte-identical to C's.

No ibuf tree, trx sys, rseg or dict pages exist in .ibd files. Space ids come from `fil_system->max_assigned_id + 1`.

---

## 10. Divergences in the current Rust code (ranked)

Paths are relative to the worktree root `src/`. Rows whose problem starts with **Fixed** have been corrected on main and are kept for traceability.

### Critical: every file the Rust code writes is unreadable by 1.0.6, and the reverse

| # | Rust location | Problem | Correct (reference) |
|---|---|---|---|
| 1 | `page/page0page.rs:115` | `PAGE_DATA = PAGE_HEADER + 36 + 2*FSEG_PAGE_DATA` = 150. This shifts infimum, supremum, heap top and every record by 56 bytes. | `+ 2*FSEG_HEADER_SIZE` gives 94 (`include/page0page.h:100`) |
| 2 | `buf/buf0flu.rs:392-406` | Writes the page LSN (header and trailer) **little-endian**. Writes the checksum LE. Writes the 8-byte `usize` `BUF_NO_CHECKSUM_MAGIC` LE across the whole 8-byte trailer, which destroys the LSN low half. Never computes the old checksum. | BE LSN at 16 and 16376; new checksum at 0; old checksum in the trailer's first 4 bytes; LSN low 4 bytes kept (`buf/buf0flu.c:710-726`) |
| 3 | `page/page0page.rs:1246-1249` | Checksum is `crc32fast` over `[4 .. 16346)`. | `ut_fold_binary(page[4..26]) + ut_fold_binary(page[38..16376])`, plus the old checksum `fold(page[0..26])` (`buf/buf0buf.c:317-362`) |
| 4 | `fut/fut0lst.rs:83,87,104,131,136,146` | `FilAddr` and list LEN are read and written **little-endian**. `fsp/fsp0fsp.rs:2392-2470` parses the same structures BE, so the two modules disagree with each other. | BE (`include/fut0lst.ic`) |
| 5 | `buf/buf0dblwr.rs:119,270-277` | Doublewrite `page_no` is 0 ("todo"), so every batch is written over **page 0** of space 0 (the FSP header). The buffer is 10 pages and has no TRX_SYS doublewrite header. | Pages 64..191, header at trx-sys page offset 16184, magic 536853855 (`include/trx0sys.h:443-488`) |
| 6 | `dict/dict0types.rs:383,413` and `btr/btr0btr.rs:308,582` | Node-pointer child page number is written with `to_le_bytes`. It is read with `usize::from_le_bytes` on a 4-byte slice at :308 (panics: needs 8 bytes) and `u32::from_le_bytes` at :582. | 4-byte BE (`dict/dict0dict.c:3992`, `include/btr0btr.ic:296`) |
| 7 | `fil/fil0fil.rs:695-696` | Space id at offset 34 of the new .ibd page 0 is written LE. | BE (`fil/fil0fil.c:2769`) |
| 8 | `log/log0log.rs:245,268,286,305-307,324,346,363,386,449,459` | **Fixed** (`log/log0block.rs`): BE fields, 2-byte DATA_LEN. Was: Every log block header and trailer field is LE. `HDR_DATA_LEN` is written as **4** bytes, which overlaps `FIRST_REC_GROUP` at 6. | BE; DATA_LEN is 2 bytes (`include/log0log.h:607-643`) |
| 9 | `log/log0log.rs:418` | **Fixed**: `sum = 1`, golden-tested. Was: Block checksum starts with `sum = 0`. | `sum = 1` (`include/log0log.ic:236`) |
| 10 | `log/log0log.rs:635-637` | **Fixed**: stride is 512. Was: `block_store_checksum(block_offset + i)` steps by 1 byte instead of 512. | `buf + i*512` (`log/log0log.c:1313`) |
| 11 | `mach/mach0data.rs:120-133,180-197` | **Fixed**: one 1.0.6 form per range, bounds-checked parsers, golden vectors from the reference. Was: `mach_write_compressed` and `mach_parse_compressed` use MySQL-8 "extended" encodings for values ≥ `0xFF000000`. For example, `FIL_NULL` and `UNIV_SQL_NULL` become 2 bytes `FB FF`. | Always 5 bytes `F0 xx xx xx xx` (`include/mach0data.ic:202-225`) |
| 12 | `ut/ut0rnd.rs:6-7` | **Fixed**: all folds are the reference ones; the checkpoint uses `ut_fold_binary`. Was: `ut_fold_string` is `xxh3`. It is used for the checkpoint checksum (`log/log0log.rs:866`). | `ut_fold_ulint_pair` / `ut_fold_binary` (`include/ut0rnd.ic:165-230`) |

### High: redo log, FSP and record semantics

| # | Rust location | Problem | Correct (reference) |
|---|---|---|---|
| 13 | `mtr/mtr0log.rs:326` | **Fixed**: header is `compressed(page_no)`. Was: Initial log record writes `page_get_space_id()` as the page number. | `compressed(page_no)` (`include/mtr0log.ic:225`) |
| 14 | `mtr/mtr0log.rs:99-107` | **Fixed**: `compressed(value)`. Was: MLOG_1/2/4BYTES body is a fixed 4-byte value. | `compressed(value)` (`mtr/mtr0log.c:283`) |
| 15 | `mtr/mtr0mtr.rs:262-268` and `mtr/mtr0log.rs:226` | **Fixed** (encoding): `Mtr::close_log_group`; the write into the log follows with the log writer. Was: No `MLOG_SINGLE_REC_FLAG` logic in commit. Multi-rec end is not conditional on `n_log_recs > 1`. | `mtr/mtr0mtr.c:125-131` |
| 16 | `mtr/mtr0types.rs:104,121` | **Fixed**: all types 1-51, biggest 51. Was: Defines `MLogFullPage = 28` and `MLogBiggestType = 47`. Types 27 and 36-51 are missing. | Section 6 table; biggest = 51 |
| 17 | `log/log0log.rs:834-890` | **Fixed** (`log/log0group.rs` `Checkpoint`). Was: Checkpoint is incomplete: `OFFSET` written as 0; checksum is xxh3 and covers the wrong field; no `CHECKSUM_2`, `FSP_FREE_LIMIT` or `FSP_MAGIC_N`; it fills `log_group.checkpoint_buf` but writes `self.group.checkpoint_buf`. | Section 6 (`log/log0log.c:1764-1860`) |
| 18 | `log/log0log.rs:146` | **Fixed** (`LogGroupGeometry`). Was: `group_calc_size_offset` is `offset - (1 + offset/file_size)`, missing the `* LOG_FILE_HDR_SIZE` factor. `:175` passes `group.lsn` where `group.lsn_offset` is required. | `log/log0log.c:521-530,555-600` |
| 19 | `log/` and `srv/srv0srv.rs:56` | **Fixed** (writer: `Log::create` creates every `ib_logfile*`, and `log/log0log.rs` writes file headers as `log_group_write_buf` does; checked against the C library's files by `harness/tests/redo_oracle.rs`. Startup: `srv/srv0start.rs` creates the log files or opens them and runs recovery, `log/log0recovery.rs`). Was: No log file header (GROUP_ID, START_LSN, `"    "`) is ever written. Only `ib_logfile0` exists. | `log/log0log.c:1160-1215` |
| 20 | ~~`fsp/fsp0fsp.rs:1406-1417`~~ **fixed** | `FSP_SEG_ID` is written as 4 bytes of 0. | 8-byte dulint = 1 (`fsp/fsp0fsp.c:1010`) |
| 21 | ~~`fsp/fsp0fsp.rs:1378`~~ **fixed** | Header init forces flags 0. It never sets `FIL_PAGE_TYPE = FSP_HDR`; that is still to be verified at call sites. | `fsp/fsp0fsp.c:990-1002` |
| 22 | ~~`fsp/fsp0fsp.rs:386-421`~~ **fixed** | `fill_free_list` marks pages 0-3 used, leaves the extent in `FSP_FREE` and never updates `FSP_FREE_LIMIT`. It also never creates XDES/ibuf-bitmap pages at multiples of 16384, never adds 2 to `FRAG_N_USED`, and always passes `init_space=true` (including space 0). | Pages 0 and 1 used, state `FREE_FRAG`, list `FSP_FREE_FRAG`, `FRAG_N_USED += 2`, ibuf bitmap at page 1 (`fsp/fsp0fsp.c:1391-1480`) |
| 23 | `page/page0page.rs:142-146` | `PAGE_LEFT..PAGE_NO_DIRECTION` = 0..4. | 1..5 (`include/page0page.h:132-136`) |
| 24 | `page/page0page.rs:864,888` | Infimum and supremum data are `"infimumr"` / `"supremumr"`. | `"infimum\0"` / `"supremum\0"` (redundant) or `"supremum"` (compact) |
| 25 | `page/page0page.rs:909` | `PAGE_LAST_INSERT` is initialized to `0xFFFF`. | 0 (`page/page0page.c:451`) |
| 26 | `page/page0page.rs` `page_create` | `FIL_PAGE_TYPE = INDEX (17855)` is not written; `FilPageType::Index` is never used. The heap-to-directory area is not zeroed. | `page/page0page.c:364,456` |
| 27 | `rem/rem0rec.rs:420` and `:1171-1190` | `rec_set_info_bits(dtuple.info_bits)` does not mask, so status bits (`NODE_PTR=1`, `INFIMUM=2`) land in the n_owned nibble. | `info & REC_INFO_BITS_MASK` (`rem/rem0rec.c:955`) |
| 28 | `rem/rem0rec.rs:426` | 1-byte offsets are chosen when `data_size < 0x7F`. This disagrees with `rec_get_converted_extra_size` (`<=`, :949), so a record with exactly 127 data bytes is sized for one format and written in the other. | `data_size <= REC_1BYTE_OFFS_LIMIT` (`rem/rem0rec.c:962`) |
| 29 | `rem/rem0rec.rs:470-500` and `:1043` | The extern bit `0x4000` is never set. `rec_nth_external` tests `(start_off & 0x3FFF) == 0x4000`, which is always false. | Set on the 2-byte end-info; test `end_info & 0x4000` (`include/rem0rec.ic:129`) |
| 30 | `trx/trx0undo.rs:317,324` | **Fixed**: much-compressed. Was: undo_no and table_id use `mach_uint64_write_compressed`, which is always 5 bytes or more. | `mach_dulint_write_much_compressed` (`trx/trx0rec.c:245-246`) |
| 31 | `trx/trx0undo.rs:333-360` | **Fixed** (`trx/trx0rec.rs`, oracle-checked by `harness/tests/c_oracle_undo.rs`). Was: the next-pointer and `PAGE_FREE` were the *relative* size, the trailing 2-byte record start was missing, NULL length was `u32::MAX`, a full page panicked and `undo_no` was never incremented. | Absolute end offset, trailing u16 start, `UNIV_SQL_NULL` as 5-byte compressed (`trx/trx0rec.c:160-200`) |

### Medium: missing structures

| # | Rust location | Problem | Correct (reference) |
|---|---|---|---|
| 32 | `rem/rem0rec.rs:35`, `page/page0page.rs:118-125` | Only REDUNDANT format exists. There is no COMPACT header, null bitmap, variable-length array, relative next pointer, `PAGE_N_HEAP` bit 15, or COMPACT infimum/supremum. | Section 5 |
| 33 | `fsp/fsp0types.rs`, `trx/trx0sys.rs` | ~~No fixed system page numbers (3-7). No trx-sys header, rseg header, dict header.~~ **Fixed** (`trx0sys`, `trx0rseg`, `dict0boot`, `fsp0sys::create_system_tablespace`; oracle-checked). Still missing: the SYS_* bootstrap table records, SYS_FOREIGN. No BLOB pages or 20-byte extern refs. Undo segment/log headers, `TRX_UNDO_DICT_TRANS` and the XA fields are **fixed** (`trx/trx0undo.rs`). | Sections 3, 5, 7, 8 |
| 34 | `buf/` | No `buf_page_is_corrupted` equivalent on read (LSN-trailer check, dual checksum acceptance including `0xDEADBEEF` and 0). | `buf/buf0buf.c:369-466` |
| 35 | `fil/fil0types.rs:341-360` | ~~`FilPageType` lacks `IBUF_FREE_LIST = 4`, `IBUF_BITMAP = 5`, `ZBLOB = 11` and `ZBLOB2 = 12`.~~ **Fixed** (and compressed BLOB pages are written and read: `btr/btr0blob.rs`). | `include/fil0fil.h:131-144` |
| 36 | `innodb/innodb0types.rs:18` | `UNIV_SQL_NULL = usize::MAX`. Anything that serializes it (undo, redo) must use `0xFFFFFFFF`. | `include/univ.i:345` |
| 37 | `buf/buf0types.rs:27` | `BUF_NO_CHECKSUM_MAGIC` is `usize`. Writing it with `to_*_bytes` produces 8 bytes. | u32 `0xDEADBEEF` |
| 38 | API, `tests/test0utils.rs:350` | There is no `ib_col_set_value` equivalent. Integer columns must be BE with the 1.0.6 sign-bit rule from section 5. Test helpers write unsigned values LE. | `include/mach0data.ic:821-838` |

### Fixed by the fsp rewrite (`src/fsp`, `src/fut`)

Rows 20-22 above, plus these, each covered by a golden-byte or behaviour test in `fsp/fsp0fsp_tests.rs` / `fut/fut0lst_test.rs`:

- The extent descriptor list node was read and written at descriptor offset 0 (over `XDES_ID`); it is at `XDES_FLST_NODE = 8`.
- The segment fragment array was at inode offset 50 (over `FSEG_MAGIC_N`); it is at `FSEG_FRAG_ARR = 64`.
- List persistence wrote the base node twice and `alloc_free_extent` passed the neighbours of the removed node swapped to the list removal.
- A new inode page never got its FIL page number, space id or `INODE` page type.
- The space header was not given page type `FSP_HDR`; ibuf bitmap pages were never created; extents were never moved between `FREE`, `FREE_FRAG` and `FULL_FRAG`; segment allocation was a page counter.

### Matches the reference (verified)

- `mach_write_to_N` and `mach_read_from_N` are BE (`mach/mach0data.rs`).
- FSP, XDES and FSEG offset constants and `FSEG_MAGIC_N_VALUE`.
- XDES bit addressing.
- Page header field offsets 0..36.
- REDUNDANT header bit-field constants.
- `DATA_*` type and length constants.
- `TRX_UNDO_*` page and log-header offsets that exist.
- MLOG values 1-51 (`mtr/mtr0types.rs`).
- `LOG_BLOCK_*` and checkpoint offsets up to `CHECKSUM_1` (288).
- `LOG_START_LSN = 8192`.
- `block_convert_lsn_to_no`.
- `group_calc_real_offset`.
- `buf_page_create` FIL header init.
- `float` / `double` stored LE.
