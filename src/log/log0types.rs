//! Redo log constants and on-disk offsets.
//!
//! ref: include/log0log.h. Every multi-byte field is big-endian
//! (`mach_write_to_N`). See docs/compat/ON_DISK.md section 6.
//!
//! [`LogBlock`], [`LogFileHeaderBlock`] and [`CheckpointBlock`] derive
//! `IntoBytes`, so they can be written in place through `of_mut`. That is
//! right only because the log files are not pages: these writes have no redo
//! record. The page headers, such as
//! [`FilHeader`](crate::fil::fil0types::FilHeader), must never derive it.

use std::mem::{offset_of, size_of};

use zerocopy::{
    FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned,
    big_endian::{U16, U32, U64},
};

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

/// A log block: the header, the record bytes and the trailer. The
/// functions of [`log0block`](crate::log::log0block) access the fields.
#[derive(FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned)]
#[repr(C)]
pub struct LogBlock {
    /// `LOG_BLOCK_HDR_NO`: the block number, and in the highest bit the
    /// flush bit ([`LOG_BLOCK_FLUSH_BIT_MASK`]).
    pub hdr_no: U32,
    /// `LOG_BLOCK_HDR_DATA_LEN`.
    pub data_len: U16,
    /// `LOG_BLOCK_FIRST_REC_GROUP`.
    pub first_rec_group: U16,
    /// `LOG_BLOCK_CHECKPOINT_NO`: the low 4 bytes of the number.
    pub checkpoint_no: U32,
    /// The record bytes.
    pub data: [u8; LOG_BLOCK_DATA_SIZE],
    /// `LOG_BLOCK_CHECKSUM`: of all bytes before it. Before InnoDB 3.23.52
    /// the block number.
    pub checksum: U32,
}

const _: () = {
    assert!(offset_of!(LogBlock, hdr_no) == LOG_BLOCK_HDR_NO);
    assert!(offset_of!(LogBlock, data_len) == LOG_BLOCK_HDR_DATA_LEN);
    assert!(
        offset_of!(LogBlock, first_rec_group) == LOG_BLOCK_FIRST_REC_GROUP
    );
    assert!(offset_of!(LogBlock, checkpoint_no) == LOG_BLOCK_CHECKPOINT_NO);
    assert!(offset_of!(LogBlock, data) == LOG_BLOCK_HDR_SIZE);
    assert!(
        offset_of!(LogBlock, checksum) == LOG_BLOCK_SIZE - LOG_BLOCK_CHECKSUM
    );
    assert!(size_of::<LogBlock>() == LOG_BLOCK_SIZE);
};

impl LogBlock {
    /// The block at the start of `block`. Panics if it is shorter than a
    /// block (a programming error).
    #[inline]
    pub fn of(block: &[u8]) -> &Self {
        match Self::ref_from_prefix(block) {
            Ok((b, _)) => b,
            Err(_) => panic!("{} bytes are no log block", block.len()),
        }
    }

    /// Like [`of`](Self::of), to write the fields.
    #[inline]
    pub fn of_mut(block: &mut [u8]) -> &mut Self {
        let len = block.len();
        match Self::mut_from_prefix(block) {
            Ok((b, _)) => b,
            Err(_) => panic!("{len} bytes are no log block"),
        }
    }
}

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

/// The fields at the start of a log file. The rest of the first block is
/// unused.
#[derive(FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned)]
#[repr(C)]
pub struct LogFileHeaderBlock {
    /// `LOG_GROUP_ID`.
    pub group_id: U32,
    /// `LOG_FILE_START_LSN`.
    pub start_lsn: U64,
    /// `LOG_FILE_NO`.
    pub file_no: U32,
    /// `LOG_FILE_WAS_CREATED_BY_HOT_BACKUP`.
    pub created_by: [u8; LOG_FILE_WAS_CREATED_BY_HOT_BACKUP_LEN],
}

const _: () = {
    assert!(offset_of!(LogFileHeaderBlock, group_id) == LOG_GROUP_ID);
    assert!(offset_of!(LogFileHeaderBlock, start_lsn) == LOG_FILE_START_LSN);
    assert!(offset_of!(LogFileHeaderBlock, file_no) == LOG_FILE_NO);
    assert!(
        offset_of!(LogFileHeaderBlock, created_by)
            == LOG_FILE_WAS_CREATED_BY_HOT_BACKUP
    );
    assert!(
        size_of::<LogFileHeaderBlock>()
            == LOG_FILE_WAS_CREATED_BY_HOT_BACKUP
                + LOG_FILE_WAS_CREATED_BY_HOT_BACKUP_LEN
    );
};

impl LogFileHeaderBlock {
    /// The header at the start of `file`. Panics if it is shorter than the
    /// header (a programming error).
    pub fn of(file: &[u8]) -> &Self {
        match Self::ref_from_prefix(file) {
            Ok((h, _)) => h,
            Err(_) => panic!("{} bytes are no log file header", file.len()),
        }
    }

    /// Like [`of`](Self::of), to write the fields.
    pub fn of_mut(file: &mut [u8]) -> &mut Self {
        let len = file.len();
        match Self::mut_from_prefix(file) {
            Ok((h, _)) => h,
            Err(_) => panic!("{len} bytes are no log file header"),
        }
    }
}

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

/// An entry of the group array of a checkpoint block.
#[derive(FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned)]
#[repr(C)]
pub struct CheckpointGroup {
    /// `LOG_CHECKPOINT_ARCHIVED_FILE_NO`.
    pub archived_file_no: U32,
    /// `LOG_CHECKPOINT_ARCHIVED_OFFSET`.
    pub archived_offset: U32,
}

/// A checkpoint block. [`Checkpoint`](crate::log::log0group::Checkpoint)
/// has the decoded values.
#[derive(FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned)]
#[repr(C)]
pub struct CheckpointBlock {
    /// `LOG_CHECKPOINT_NO`.
    pub no: U64,
    /// `LOG_CHECKPOINT_LSN`.
    pub lsn: U64,
    /// `LOG_CHECKPOINT_OFFSET`.
    pub offset: U32,
    /// `LOG_CHECKPOINT_LOG_BUF_SIZE`.
    pub log_buf_size: U32,
    /// `LOG_CHECKPOINT_ARCHIVED_LSN`.
    pub archived_lsn: U64,
    /// `LOG_CHECKPOINT_GROUP_ARRAY`.
    pub groups: [CheckpointGroup; LOG_MAX_N_GROUPS],
    /// `LOG_CHECKPOINT_CHECKSUM_1`: of all bytes before it.
    pub checksum_1: U32,
    /// `LOG_CHECKPOINT_CHECKSUM_2`: of the bytes from `lsn` up to and
    /// including `checksum_1`.
    pub checksum_2: U32,
    /// `LOG_CHECKPOINT_FSP_FREE_LIMIT`: in no checksum.
    pub fsp_free_limit: U32,
    /// `LOG_CHECKPOINT_FSP_MAGIC_N`: in no checksum.
    pub fsp_magic_n: U32,
    /// The rest of the block.
    pub unused: [u8; LOG_BLOCK_SIZE - LOG_CHECKPOINT_SIZE],
}

const _: () = {
    assert!(
        offset_of!(CheckpointGroup, archived_file_no)
            == LOG_CHECKPOINT_ARCHIVED_FILE_NO
    );
    assert!(
        offset_of!(CheckpointGroup, archived_offset)
            == LOG_CHECKPOINT_ARCHIVED_OFFSET
    );
    assert!(size_of::<CheckpointGroup>() == 8);
    assert!(offset_of!(CheckpointBlock, no) == LOG_CHECKPOINT_NO);
    assert!(offset_of!(CheckpointBlock, lsn) == LOG_CHECKPOINT_LSN);
    assert!(offset_of!(CheckpointBlock, offset) == LOG_CHECKPOINT_OFFSET);
    assert!(
        offset_of!(CheckpointBlock, log_buf_size)
            == LOG_CHECKPOINT_LOG_BUF_SIZE
    );
    assert!(
        offset_of!(CheckpointBlock, archived_lsn)
            == LOG_CHECKPOINT_ARCHIVED_LSN
    );
    assert!(offset_of!(CheckpointBlock, groups) == LOG_CHECKPOINT_GROUP_ARRAY);
    assert!(
        offset_of!(CheckpointBlock, checksum_1) == LOG_CHECKPOINT_CHECKSUM_1
    );
    assert!(
        offset_of!(CheckpointBlock, checksum_2) == LOG_CHECKPOINT_CHECKSUM_2
    );
    assert!(
        offset_of!(CheckpointBlock, fsp_free_limit)
            == LOG_CHECKPOINT_FSP_FREE_LIMIT
    );
    assert!(
        offset_of!(CheckpointBlock, fsp_magic_n) == LOG_CHECKPOINT_FSP_MAGIC_N
    );
    assert!(offset_of!(CheckpointBlock, unused) == LOG_CHECKPOINT_SIZE);
    assert!(size_of::<CheckpointBlock>() == LOG_BLOCK_SIZE);
};

impl CheckpointBlock {
    /// The block at the start of `block`, to write the fields. Panics if it
    /// is shorter than a block (a programming error). To read a block, use
    /// [`Checkpoint::parse`](crate::log::log0group::Checkpoint::parse),
    /// which checks it.
    pub fn of_mut(block: &mut [u8]) -> &mut Self {
        let len = block.len();
        match Self::mut_from_prefix(block) {
            Ok((b, _)) => b,
            Err(_) => panic!("{len} bytes are no checkpoint block"),
        }
    }
}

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
