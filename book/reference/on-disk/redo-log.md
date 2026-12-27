# Redo log format

## Files and blocks

The redo log group is `n` files of equal size (`ib_logfile0` ..
`ib_logfile{n-1}`), treated as one circular byte stream that skips each file's
2 KiB header. Everything is written in 512-byte **log blocks**
(`OS_FILE_LOG_BLOCK_SIZE`).

### Log file header (first 2048 bytes of each file)

```text
 offset  len  field
 ------  ---  ---------------------------------------------------------------
      0    4  LOG_GROUP_ID
      4    8  LOG_FILE_START_LSN     LSN of the first data byte in this file
     12    4  LOG_FILE_NO            (archiving; unused)
     16   32  LOG_FILE_WAS_CREATED_BY_HOT_BACKUP  ASCII tag, or zeros
    512       LOG_CHECKPOINT_1       checkpoint slot 1 (first file only)
   1536       LOG_CHECKPOINT_2       checkpoint slot 2 (first file only)
   2048       LOG_FILE_HDR_SIZE      first log block
```

### Checkpoint slot

```text
 offset  len  field
 ------  ---  ---------------------------------------------------------------
      0    8  LOG_CHECKPOINT_NO          checkpoint number (slot = no % 2)
      8    8  LOG_CHECKPOINT_LSN         checkpoint LSN
     16    4  LOG_CHECKPOINT_OFFSET      byte offset of that LSN in the group
     20    4  LOG_CHECKPOINT_LOG_BUF_SIZE
     24    8  LOG_CHECKPOINT_ARCHIVED_LSN
     32  256  group array (32 x 8 bytes; archiving, unused)
    288    4  LOG_CHECKPOINT_CHECKSUM_1  fold of bytes [0, 288)
    292    4  LOG_CHECKPOINT_CHECKSUM_2  fold of bytes [8, 292)
    296    4  LOG_CHECKPOINT_FSP_FREE_LIMIT
    300    4  LOG_CHECKPOINT_FSP_MAGIC_N   1441231243
    304       end
```

Recovery reads both slots, discards any with a bad checksum, and uses the one
with the larger checkpoint number.

### Log block

```text
 0          4      6      8          12                           508      512
 +----------+------+------+----------+----------------------------+--------+
 | hdr_no   | len  | first| ckpt_no  |       log record bytes      |checksum|
 | (+flush) |      | rec  | (low 32) |                             |        |
 +----------+------+------+----------+----------------------------+--------+
```

- `LOG_BLOCK_HDR_NO` (4): block number, derived from the LSN
  (`(lsn / 512) & 0x3FFFFFFF) + 1`); the top bit (`0x80000000`) is the *flush bit*,
  set on the first block of each write to the file.
- `LOG_BLOCK_HDR_DATA_LEN` (2): bytes used in the block including the 12-byte
  header (512 if full).
- `LOG_BLOCK_FIRST_REC_GROUP` (2): offset of the first mtr record group that
  *starts* in this block, or 0 if a group spans the whole block. Recovery uses it
  to find a record boundary.
- `LOG_BLOCK_CHECKPOINT_NO` (4): low 32 bits of the checkpoint number at write
  time.
- `LOG_BLOCK_CHECKSUM` (4, trailer): a simple shift-and-add checksum over the
  first 508 bytes (not CRC32; see `ON_DISK.md` for the exact definition).

Records flow across block boundaries freely; the LSN counts every byte of the
stream *including* block headers and trailers, so LSN ↔ file offset conversion
is pure arithmetic.

## Compressed integers

Redo (and undo) records use a variable-length encoding for 32-bit values:

| Value range | Bytes | First byte |
|---|---|---|
| `< 0x80` | 1 | `0xxxxxxx` |
| `< 0x4000` | 2 | `10xxxxxx` |
| `< 0x200000` | 3 | `110xxxxx` |
| `< 0x10000000` | 4 | `1110xxxx` |
| otherwise | 5 | `11110000` then 4 bytes |

64-bit values ("dulint") are written as a compressed high 32 bits followed by
4 bytes for the low 32 bits.

## Record format

```text
 +------+-------------------+-------------------+------------------ ... -+
 | type | space id (compr.) | page no (compr.)  | type-specific body     |
 |  1   |       1..5        |       1..5        |                        |
 +------+-------------------+-------------------+------------------ ... -+
```

- **type**: an `MLOG_*` value. Bit `0x80` (`MLOG_SINGLE_REC_FLAG`) is set on the
  type of an mtr's only record.
- If an mtr wrote several records, they are followed by a 1-byte
  `MLOG_MULTI_REC_END` (31) record with no space/page.

Bodies of the simplest records:

| Type | Value | Body |
|---|---|---|
| `MLOG_1BYTE`, `2BYTES`, `4BYTES` | 1, 2, 4 | page offset (2) + value (compressed) |
| `MLOG_8BYTES` | 8 | page offset (2) + value (compressed 64-bit) |
| `MLOG_WRITE_STRING` | 30 | page offset (2) + length (2) + bytes |
| `MLOG_INIT_FILE_PAGE` | 29 | empty |
| `MLOG_PAGE_CREATE` / `MLOG_COMP_PAGE_CREATE` | 19 / 37 | empty |
| `MLOG_FILE_CREATE` / `RENAME` / `DELETE` | 33 / 34 / 35 | name length (2) + name, (rename: + new name) |

Record-level types (`MLOG_REC_INSERT` 9, `MLOG_REC_CLUST_DELETE_MARK` 10,
`MLOG_REC_SEC_DELETE_MARK` 11, `MLOG_REC_UPDATE_IN_PLACE` 13, `MLOG_REC_DELETE`
14, list deletes and copies 15–17, `MLOG_PAGE_REORGANIZE` 18, `MLOG_REC_MIN_MARK`
26) have compact twins in the range 36–46. A compact twin prefixes the body with
an index field description, so recovery can parse compact records without the
data dictionary: `n` (2), `n_uniq` (2), then `n` 2-byte entries (bit 15 = NOT
NULL, the rest the fixed length, or 0 / `0x7FFF` for variable-length fields).

| Type | Body after the (optional) index description |
|---|---|
| `REC_INSERT` | cursor record offset (2), `compressed(end_seg_len)`; if bit 0 of `end_seg_len` is set: info bits (1), `compressed(origin offset)`, `compressed(mismatch index)`; then `end_seg_len >> 1` record bytes |
| `REC_CLUST_DELETE_MARK` | flags (1), value (1), sys values, record offset (2) |
| `REC_SEC_DELETE_MARK` | value (1), record offset (2) |
| `REC_UPDATE_IN_PLACE` | flags (1), sys values, record offset (2), info bits (1), `compressed(n)`, then per field `compressed(field_no)`, `compressed(len)` and `len` bytes (`len = 0xFFFFFFFF` is SQL NULL, no bytes) |
| `REC_DELETE`, `LIST_END_DELETE`, `LIST_START_DELETE` | record offset (2) |
| `LIST_END_COPY_CREATED` | length (4), then that many bytes of short-form inserts (an insert without the cursor offset) |
| `PAGE_REORGANIZE` | nothing |
| `REC_MIN_MARK` | record offset (2) |
| `UNDO_INSERT` | length (2) + undo record bytes |
| `UNDO_INIT` | `compressed(undo type)` |
| `UNDO_HDR_CREATE`, `UNDO_HDR_REUSE` | dulint-compressed trx id |
| `UNDO_ERASE_END`, `UNDO_HDR_DISCARD`, `IBUF_BITMAP_INIT` | nothing |
| `FILE_CREATE2` (47) | flags (4), then as `FILE_CREATE` |

"Sys values" are `compressed(position of DB_TRX_ID)`, the 7-byte roll pointer
and the dulint-compressed trx id. 1.0.6 defines types up to 51; 48–51 are the
`MLOG_ZIP_*` records for compressed pages:

| Type | Body |
|---|---|
| `ZIP_WRITE_NODE_PTR` (48) | page offset (2), offset on the compressed page (2), child page number (4) |
| `ZIP_WRITE_BLOB_PTR` (49) | page offset (2), offset on the compressed page (2), BLOB pointer (20) |
| `ZIP_WRITE_HEADER` (50) | offset (1), length (1), bytes of the page header |
| `ZIP_PAGE_COMPRESS` (51) | data length (2), trailer length (2), `FIL_PAGE_PREV` (4), `FIL_PAGE_NEXT` (4), the compressed page from `FIL_PAGE_TYPE` to the end of its modification log, the uncompressed trailer |

They are parsed like the others; applying them needs the compressed page
image (`page0zip::page_zip_apply_log_rec_body`). Type 28 is unused
(`MLOG_LSN` exists only in debug builds).

Four types don't exist in 1.0.6. They belong to the page formats that it doesn't know
([index pages](index-page.md#the-prefix-format)):

| Type | Body |
|---|---|
| `PAGE_CREATE_PREFIX` (52) | nothing |
| `PAGE_SET_HIGH_KEY` (53) | flags (1), size of its record header (2), length (2), the high key |
| `PAGE_CREATE_TRUNCATED` (54) | nothing |
| `PAGE_SET_LIMITS` (55) | index description, flags (1), `P` (2), `K` (2), `L` (2), the high key (`K` bytes), the rest of the low key (`L` bytes) |

Number 53 is only for pages in the prefix format, and 55 only for those in the truncated
format. `P` is the number of key bytes that each record of the page leaves out. If 55 changes
it, replay writes all records of the page again. Therefore it has the description of the index.
A `COMP_REC_INSERT` on such a page has the bytes as they are on the page, without the first `P`
bytes of the key.

The exact body of every type is listed in
[`docs/compat/ON_DISK.md`](https://github.com/inno-rs/inno-rs/blob/main/docs/compat/ON_DISK.md).

## Where this crate stands

- `src/log/log0types.rs` has every block, file-header and checkpoint offset.
  `src/log/log0block.rs` reads and writes block headers, trailers and checksums,
  and `src/log/log0group.rs` maps LSNs to group offsets and writes and validates
  file headers and checkpoint blocks. Golden values come from the compiled 1.0.6
  functions.
- `src/mtr/mtr0types.rs` has all `MLOG_*` types of 1.0.6 (1–51), 52 and 53 for the
  [prefix format](index-page.md#the-prefix-format), and 54 and 55 for the
  [truncated format](index-page.md#the-truncated-format). `src/log/log0recv.rs`
  models every record as a typed `MlogRecord`. Its `encode` writes the reference
  bytes, and `recv_parse_log_rec` / `recv_parse_mtr_group` parse records and mtr
  groups with bounds checks, reporting input as incomplete, corrupt or
  unsupported. Proptest round trips cover every type.
- `MtrPage` in `src/mtr/mtr0mtr.rs` writes a record for each change of a page, and
  `Mtr::commit` applies the single-record flag or `MLOG_MULTI_REC_END`.
- `src/log/log0log.rs` is the log writer. It appends groups to the buffer with
  the 1.0.6 LSN accounting, writes blocks to the files (flush bit, copied-up last
  block, checksums, file headers) and writes checkpoints.
  `recv_scan_log` reads a log group back from any LSN.
- `harness/tests/redo_oracle.rs` (feature `c-oracle`) cross-checks the format
  against the C library. It runs the scenarios on the C engine, then reads its
  `ib_logfile*`. The file header, the checkpoints, every block checksum and
  every record must parse and validate. Replaying the parsed mtr groups through
  the Rust writer must then produce the same block bytes, apart from the flush
  bit, the checkpoint number and the checksum.
- `src/log/log0recovery.rs` recovers from the newest checkpoint as 1.0.6 does.
  The scan stops at the first block whose number or checksum does not match its
  position, at a block whose checkpoint number is more than 2^31 behind the
  previous block's (left over from before an earlier recovery), or after a block
  with `DATA_LEN < 512`. An mtr group that does not end inside the scanned log
  (a multi-record group without `MLOG_MULTI_REC_END`) is not applied, and the
  log continues where the last complete group ends. Each applied record stamps
  `start_lsn + body length` as the page LSN; the page is then written with the
  end LSN of its last mtr group. After the scan the checkpoint is written again
  with the next checkpoint number, and the next checkpoint reuses that number.
- `harness/tests/recovery_oracle.rs` (feature `c-oracle`) cross-checks recovery
  against the C library. The C engine is killed in the middle of a workload,
  and copies of its files are recovered once by the Rust recovery and once by
  the C engine. Every page with the same LSN in both copies must be
  byte-identical, every Rust-recovered page must pass the checksum test, and
  the C engine must start on the Rust-recovered files and read the same rows.
- `harness/tests/c_oracle_roundtrip.rs` has our engine recover the C
  engine's crashes and the C engine recover ours, on the same files.

See [mtr and log](../architecture/mtr-log.md) for the writer, the checkpoints and the
differences from 1.0.6.
