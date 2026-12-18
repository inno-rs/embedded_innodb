//! Redo log constants and on-disk offsets.
//!
//! ref: include/log0log.h. Every multi-byte field is big-endian
//! (`mach_write_to_N`). See docs/compat/ON_DISK.md section 6.

use crate::innodb::innodb0types::{IB_FILE_BLOCK_SIZE, Lsn, UNIV_PAGE_SIZE};

/// `OS_FILE_LOG_BLOCK_SIZE`: the redo log is written in 512-byte blocks.
pub const LOG_BLOCK_SIZE: usize = IB_FILE_BLOCK_SIZE;

/// The counting of LSNs starts from this value (one log block per 512
/// bytes of a 16 KiB page; every record has a non-zero start LSN).
///
/// ref: include/log0log.h `LOG_START_LSN`.
pub const LOG_START_LSN: Lsn = 16 * LOG_BLOCK_SIZE as Lsn;

// ---------------------------------------------------------------------------
// Log block header and trailer (include/log0log.h:607-643).

/// Block number (4 bytes). Must be > 0; wraps at 1G. The highest bit is
/// the flush bit, set in the first block of each write to the file.
pub const LOG_BLOCK_HDR_NO: usize = 0;
/// Mask of the flush bit in `LOG_BLOCK_HDR_NO`.
pub const LOG_BLOCK_FLUSH_BIT_MASK: u32 = 0x8000_0000;
/// Bytes used in the block, including the header; `LOG_BLOCK_SIZE` when the
/// block is full (2 bytes).
pub const LOG_BLOCK_HDR_DATA_LEN: usize = 4;
/// Offset of the first mtr log record group that starts in this block, or
/// 0 if none starts here (2 bytes).
pub const LOG_BLOCK_FIRST_REC_GROUP: usize = 6;
/// Low 4 bytes of the checkpoint number at the time the block was written.
pub const LOG_BLOCK_CHECKPOINT_NO: usize = 8;
/// Size of the block header.
pub const LOG_BLOCK_HDR_SIZE: usize = 12;
/// Offset of the checksum, counted back from the end of the block.
pub const LOG_BLOCK_CHECKSUM: usize = 4;
/// Size of the block trailer.
pub const LOG_BLOCK_TRL_SIZE: usize = 4;
/// Record bytes a block can hold.
pub const LOG_BLOCK_DATA_SIZE: usize =
    LOG_BLOCK_SIZE - LOG_BLOCK_HDR_SIZE - LOG_BLOCK_TRL_SIZE;

// ---------------------------------------------------------------------------
// Log file header (include/log0log.h:680-717).

/// Log group id (4 bytes).
pub const LOG_GROUP_ID: usize = 0;
/// LSN of the start of data in this file (8 bytes).
pub const LOG_FILE_START_LSN: usize = 4;
/// 4-byte archived log file number; 0 when archiving is off.
pub const LOG_FILE_NO: usize = 12;
/// A 32-byte field: `"    "` written by the engine, or an
/// `"ibbackup <timestamp>"` label written by `ibbackup --restore`.
pub const LOG_FILE_WAS_CREATED_BY_HOT_BACKUP: usize = 16;
/// Length of the `LOG_FILE_WAS_CREATED_BY_HOT_BACKUP` field.
pub const LOG_FILE_WAS_CREATED_BY_HOT_BACKUP_LEN: usize = 32;
/// The first checkpoint block (file 0 only).
pub const LOG_CHECKPOINT_1: usize = LOG_BLOCK_SIZE;
/// The second checkpoint block (file 0 only). Checkpoints alternate between
/// the two by the parity of the checkpoint number.
pub const LOG_CHECKPOINT_2: usize = 3 * LOG_BLOCK_SIZE;
/// Size of each file's header; log data starts here.
pub const LOG_FILE_HDR_SIZE: usize = 4 * LOG_BLOCK_SIZE;

// ---------------------------------------------------------------------------
// Checkpoint block (include/log0log.h:646-677).

/// Checkpoint number (8 bytes).
pub const LOG_CHECKPOINT_NO: usize = 0;
/// Checkpoint LSN (8 bytes).
pub const LOG_CHECKPOINT_LSN: usize = 8;
/// Byte offset of the checkpoint LSN in the log group, file headers
/// included (4 bytes).
pub const LOG_CHECKPOINT_OFFSET: usize = 16;
/// Log buffer size at the time of the checkpoint (4 bytes).
pub const LOG_CHECKPOINT_LOG_BUF_SIZE: usize = 20;
/// Archived LSN (8 bytes); `u64::MAX` when archiving is off.
pub const LOG_CHECKPOINT_ARCHIVED_LSN: usize = 24;
/// Per-group archive info: `LOG_MAX_N_GROUPS` x 8 bytes.
pub const LOG_CHECKPOINT_GROUP_ARRAY: usize = 32;
/// Number of entries in the group array.
pub const LOG_MAX_N_GROUPS: usize = 32;
/// Offset of `archived_file_no` (4 bytes) inside a group array entry.
pub const LOG_CHECKPOINT_ARCHIVED_FILE_NO: usize = 0;
/// Offset of `archived_offset` (4 bytes) inside a group array entry.
pub const LOG_CHECKPOINT_ARCHIVED_OFFSET: usize = 4;
/// End of the group array.
pub const LOG_CHECKPOINT_ARRAY_END: usize =
    LOG_CHECKPOINT_GROUP_ARRAY + LOG_MAX_N_GROUPS * 8;
/// `ut_fold_binary(block[0..288])`.
pub const LOG_CHECKPOINT_CHECKSUM_1: usize = LOG_CHECKPOINT_ARRAY_END;
/// `ut_fold_binary(block[8..292])`.
pub const LOG_CHECKPOINT_CHECKSUM_2: usize = 4 + LOG_CHECKPOINT_ARRAY_END;
/// Current system tablespace free limit in MB (not covered by the
/// checksums).
pub const LOG_CHECKPOINT_FSP_FREE_LIMIT: usize = 8 + LOG_CHECKPOINT_ARRAY_END;
/// Equals [`LOG_CHECKPOINT_FSP_MAGIC_N_VAL`] if `FSP_FREE_LIMIT` is valid.
pub const LOG_CHECKPOINT_FSP_MAGIC_N: usize = 12 + LOG_CHECKPOINT_ARRAY_END;
/// Bytes of the checkpoint block that carry data.
pub const LOG_CHECKPOINT_SIZE: usize = 16 + LOG_CHECKPOINT_ARRAY_END;
/// ref: include/log0log.h `LOG_CHECKPOINT_FSP_MAGIC_N_VAL`.
pub const LOG_CHECKPOINT_FSP_MAGIC_N_VAL: u32 = 1_441_231_243;

// ---------------------------------------------------------------------------
// Log buffer sizing (log/log0log.c).

/// Margin for the free space in the log buffer before a log entry is
/// catenated.
pub const LOG_BUF_WRITE_MARGIN: usize = 4 * LOG_BLOCK_SIZE;
/// Margin for the free space in the log buffer after a log entry is
/// catenated.
pub const LOG_BUF_FLUSH_RATIO: usize = 2;
/// `LOG_BUF_WRITE_MARGIN + 4 * UNIV_PAGE_SIZE`.
pub const LOG_BUF_FLUSH_MARGIN: usize =
    LOG_BUF_WRITE_MARGIN + 4 * UNIV_PAGE_SIZE;

/// Space id of the first log group's file space.
///
/// ref: include/fil0fil.h `SRV_LOG_SPACE_FIRST_ID`.
pub const LOG_SPACE_FIRST_ID: u32 = 0xFFFF_FFF0;
