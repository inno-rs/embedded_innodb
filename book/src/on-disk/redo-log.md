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
14, list deletes and copies 15–17, `MLOG_PAGE_REORGANIZE` 18) have compact twins
in the range 36–46 that prefix the body with an index field description, so
recovery can parse compact records without the data dictionary. Undo page types
are 20–25. 1.0.6 defines types up to 51 (`MLOG_ZIP_*` for compressed pages).

The exact body of every type is listed in
[`docs/compat/ON_DISK.md`](https://github.com/inno-rs/embedded_innodb/blob/main/docs/compat/ON_DISK.md).

## Where this crate stands

`log0types.rs` has the right offsets for blocks and checkpoint slots, and
`mtr0types.rs` has the redundant-format `MLOG_*` values up to 35. The compact
(36–46) and compressed (47–51) types are missing, block header fields are
encoded little-endian, and `MLOG_nBYTES` bodies write the raw value instead of the
compressed form. See [mtr and log](../architecture/mtr-log.md).
