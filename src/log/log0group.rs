//! Log group layout: LSN to file offset mapping, the log file header and the
//! checkpoint blocks.
//!
//! A log group is `n_files` files of `file_size` bytes each, used as one
//! circular byte stream that skips the [`LOG_FILE_HDR_SIZE`]-byte header of
//! every file. An "offset" here is a byte offset in the concatenation of the
//! group's files (`file_no * file_size + offset_in_file`), headers included,
//! as in the reference.
//!
//! ref: log/log0log.c `log_group_*`, `log_group_checkpoint`,
//! `log_group_file_header_flush`; log/log0recv.c
//! `recv_check_cp_is_consistent`, `recv_find_max_checkpoint`.

use zerocopy::{FromBytes, FromZeros, IntoBytes};

use crate::{
    innodb::innodb0types::Lsn,
    log::log0types::{
        CheckpointBlock, LOG_BLOCK_SIZE, LOG_CHECKPOINT_1, LOG_CHECKPOINT_2,
        LOG_CHECKPOINT_CHECKSUM_1, LOG_CHECKPOINT_CHECKSUM_2,
        LOG_CHECKPOINT_FSP_MAGIC_N_VAL, LOG_CHECKPOINT_LSN, LOG_FILE_HDR_SIZE,
        LOG_FILE_WAS_CREATED_BY_HOT_BACKUP_LEN, LogFileHeaderBlock,
    },
    ut::ut0rnd::ut_fold_binary,
};

/// The size and number of the files of a log group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogGroupGeometry {
    /// Number of files (`ib_logfile0` .. `ib_logfile{n-1}`).
    pub n_files: u64,
    /// Size of each file in bytes, header included. A multiple of
    /// [`LOG_BLOCK_SIZE`] and larger than [`LOG_FILE_HDR_SIZE`].
    pub file_size: u64,
}

impl LogGroupGeometry {
    /// A geometry of `n_files` files of `file_size` bytes.
    ///
    /// # Panics
    ///
    /// If the geometry is not one the reference accepts (`n_files >= 1`,
    /// `file_size` a multiple of 512 and larger than the header).
    pub fn new(n_files: u64, file_size: u64) -> Self {
        assert!(n_files >= 1, "a log group needs at least one file");
        assert!(
            file_size > LOG_FILE_HDR_SIZE as u64
                && file_size.is_multiple_of(LOG_BLOCK_SIZE as u64),
            "log file size must be a multiple of 512 above the header"
        );
        Self { n_files, file_size }
    }

    /// Bytes of log data the group holds (file headers excluded).
    ///
    /// ref: log/log0log.c `log_group_get_capacity`.
    pub fn capacity(&self) -> u64 {
        (self.file_size - LOG_FILE_HDR_SIZE as u64) * self.n_files
    }

    /// Convert a real offset (headers included) to a size offset (headers
    /// excluded).
    ///
    /// ref: log/log0log.c `log_group_calc_size_offset`.
    pub fn calc_size_offset(&self, offset: u64) -> u64 {
        offset - LOG_FILE_HDR_SIZE as u64 * (1 + offset / self.file_size)
    }

    /// Convert a size offset (headers excluded) to a real offset.
    ///
    /// ref: log/log0log.c `log_group_calc_real_offset`.
    pub fn calc_real_offset(&self, offset: u64) -> u64 {
        let hdr = LOG_FILE_HDR_SIZE as u64;
        offset + hdr * (1 + offset / (self.file_size - hdr))
    }

    /// The real offset of `lsn`, given that `group_lsn` is at real offset
    /// `group_lsn_offset`.
    ///
    /// ref: log/log0log.c `log_group_calc_lsn_offset`.
    pub fn calc_lsn_offset(
        &self,
        lsn: Lsn,
        group_lsn: Lsn,
        group_lsn_offset: u64,
    ) -> u64 {
        let gr_lsn_size_offset = self.calc_size_offset(group_lsn_offset);
        let group_size = self.capacity();
        let difference = if lsn >= group_lsn {
            lsn - group_lsn
        } else {
            group_size - (group_lsn - lsn) % group_size
        };
        let offset = (gr_lsn_size_offset + difference) % group_size;
        self.calc_real_offset(offset)
    }

    /// Split a real group offset into `(file number, offset in file)`.
    pub fn file_and_offset(&self, real_offset: u64) -> (u64, u64) {
        (real_offset / self.file_size, real_offset % self.file_size)
    }
}

/// Decoded first block of a log file header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogFileHeader {
    /// `LOG_GROUP_ID`.
    pub group_id: u32,
    /// `LOG_FILE_START_LSN`: LSN of byte [`LOG_FILE_HDR_SIZE`] of the file.
    pub start_lsn: Lsn,
    /// `LOG_FILE_NO` (archiving; 0).
    pub file_no: u32,
    /// `LOG_FILE_WAS_CREATED_BY_HOT_BACKUP`: `"    "` then zeros when
    /// written by the engine.
    pub created_by: [u8; LOG_FILE_WAS_CREATED_BY_HOT_BACKUP_LEN],
}

impl LogFileHeader {
    /// Parse the first [`LOG_BLOCK_SIZE`] bytes of a log file.
    pub fn parse(block: &[u8]) -> Self {
        let h = LogFileHeaderBlock::of(block);
        Self {
            group_id: h.group_id.get(),
            start_lsn: h.start_lsn.get(),
            file_no: h.file_no.get(),
            created_by: h.created_by,
        }
    }

    /// Whether the file was restored by `ibbackup --restore`.
    pub fn created_by_hot_backup(&self) -> bool {
        self.created_by.starts_with(b"ibbackup ")
    }
}

/// Fill `block` (one [`LOG_BLOCK_SIZE`] block, zeroed by the caller as in
/// the reference's `file_header_bufs`) with the header the engine writes
/// when it starts writing a log file.
///
/// ref: log/log0log.c `log_group_file_header_flush`.
pub fn log_file_header_write(block: &mut [u8], group_id: u32, start_lsn: Lsn) {
    let h = LogFileHeaderBlock::of_mut(block);
    h.group_id.set(group_id);
    h.start_lsn.set(start_lsn);
    h.created_by[..4].copy_from_slice(b"    ");
}

/// The contents of a checkpoint block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpoint {
    /// `LOG_CHECKPOINT_NO`.
    pub no: u64,
    /// `LOG_CHECKPOINT_LSN`: recovery starts parsing here.
    pub lsn: Lsn,
    /// `LOG_CHECKPOINT_OFFSET`: real group offset of `lsn`.
    pub offset: u32,
    /// `LOG_CHECKPOINT_LOG_BUF_SIZE`.
    pub log_buf_size: u32,
    /// `LOG_CHECKPOINT_ARCHIVED_LSN` (`u64::MAX`: archiving off).
    pub archived_lsn: Lsn,
    /// `LOG_CHECKPOINT_FSP_FREE_LIMIT` in MB.
    pub fsp_free_limit: u32,
    /// `LOG_CHECKPOINT_FSP_MAGIC_N`; `FSP_FREE_LIMIT` is meaningful only if
    /// this is [`LOG_CHECKPOINT_FSP_MAGIC_N_VAL`].
    pub fsp_magic_n: u32,
}

/// Why a checkpoint block was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointError {
    /// The block is shorter than [`LOG_BLOCK_SIZE`].
    Truncated,
    /// `LOG_CHECKPOINT_CHECKSUM_1` does not match.
    Checksum1,
    /// `LOG_CHECKPOINT_CHECKSUM_2` does not match.
    Checksum2,
}

/// The value for `LOG_CHECKPOINT_CHECKSUM_1`.
fn checkpoint_checksum_1(b: &CheckpointBlock) -> u32 {
    ut_fold_binary(&b.as_bytes()[..LOG_CHECKPOINT_CHECKSUM_1])
}

/// The value for `LOG_CHECKPOINT_CHECKSUM_2`. It covers the first checksum.
fn checkpoint_checksum_2(b: &CheckpointBlock) -> u32 {
    ut_fold_binary(
        &b.as_bytes()[LOG_CHECKPOINT_LSN..LOG_CHECKPOINT_CHECKSUM_2],
    )
}

impl Checkpoint {
    /// A checkpoint as the engine writes it (archiving off).
    pub fn new(
        no: u64,
        lsn: Lsn,
        offset: u32,
        log_buf_size: u32,
        fsp_free_limit: u32,
    ) -> Self {
        Self {
            no,
            lsn,
            offset,
            log_buf_size,
            archived_lsn: u64::MAX,
            fsp_free_limit,
            fsp_magic_n: LOG_CHECKPOINT_FSP_MAGIC_N_VAL,
        }
    }

    /// The offset of the checkpoint block this checkpoint is written to:
    /// [`LOG_CHECKPOINT_1`] for an even number, [`LOG_CHECKPOINT_2`] for odd.
    pub fn slot_offset(&self) -> usize {
        if self.no & 1 == 0 { LOG_CHECKPOINT_1 } else { LOG_CHECKPOINT_2 }
    }

    /// Serialize into `block` ([`LOG_BLOCK_SIZE`] bytes). The group array
    /// is zeroed (archiving is off); the rest of the block is left as is
    /// (the reference's buffer is zeroed once at startup).
    ///
    /// ref: log/log0log.c `log_group_checkpoint`.
    pub fn write(&self, block: &mut [u8]) {
        let b = CheckpointBlock::of_mut(block);
        b.no.set(self.no);
        b.lsn.set(self.lsn);
        b.offset.set(self.offset);
        b.log_buf_size.set(self.log_buf_size);
        b.archived_lsn.set(self.archived_lsn);
        b.groups.zero();
        b.checksum_1.set(checkpoint_checksum_1(b));
        b.checksum_2.set(checkpoint_checksum_2(b));
        b.fsp_free_limit.set(self.fsp_free_limit);
        b.fsp_magic_n.set(self.fsp_magic_n);
    }

    /// Parse and validate a checkpoint block.
    ///
    /// ref: log/log0recv.c `recv_check_cp_is_consistent`.
    pub fn parse(block: &[u8]) -> Result<Self, CheckpointError> {
        let Ok((b, _)) = CheckpointBlock::ref_from_prefix(block) else {
            return Err(CheckpointError::Truncated);
        };
        if checkpoint_checksum_1(b) != b.checksum_1.get() {
            return Err(CheckpointError::Checksum1);
        }
        if checkpoint_checksum_2(b) != b.checksum_2.get() {
            return Err(CheckpointError::Checksum2);
        }
        Ok(Self {
            no: b.no.get(),
            lsn: b.lsn.get(),
            offset: b.offset.get(),
            log_buf_size: b.log_buf_size.get(),
            archived_lsn: b.archived_lsn.get(),
            fsp_free_limit: b.fsp_free_limit.get(),
            fsp_magic_n: b.fsp_magic_n.get(),
        })
    }

    /// The `FSP_FREE_LIMIT` value if the magic number marks it valid.
    pub fn valid_fsp_free_limit(&self) -> Option<u32> {
        (self.fsp_magic_n == LOG_CHECKPOINT_FSP_MAGIC_N_VAL)
            .then_some(self.fsp_free_limit)
    }
}

/// Pick the latest valid checkpoint from the header of the group's first
/// file (at least [`LOG_FILE_HDR_SIZE`] bytes). Returns the checkpoint and
/// the offset of the block it came from; on equal numbers the second slot
/// wins, as in the reference. `None` if neither block is valid.
///
/// ref: log/log0recv.c `recv_find_max_checkpoint`.
pub fn recv_find_max_checkpoint(header: &[u8]) -> Option<(Checkpoint, usize)> {
    let mut best: Option<(Checkpoint, usize)> = None;
    for field in [LOG_CHECKPOINT_1, LOG_CHECKPOINT_2] {
        let Some(block) = header.get(field..field + LOG_BLOCK_SIZE) else {
            continue;
        };
        if let Ok(cp) = Checkpoint::parse(block)
            && best.is_none_or(|(b, _)| cp.no >= b.no)
        {
            best = Some((cp, field));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::log0types::{
        LOG_CHECKPOINT_FSP_FREE_LIMIT, LOG_CHECKPOINT_SIZE, LOG_START_LSN,
    };

    fn geometry() -> LogGroupGeometry {
        // The oracle's configuration: two 4 MiB files.
        LogGroupGeometry::new(2, 4 << 20)
    }

    #[test]
    fn new_database_maps_start_lsn_to_file0_header_end() {
        let g = geometry();
        let off = g.calc_lsn_offset(
            LOG_START_LSN,
            LOG_START_LSN,
            LOG_FILE_HDR_SIZE as u64,
        );
        assert_eq!(off, LOG_FILE_HDR_SIZE as u64);
        assert_eq!(g.file_and_offset(off), (0, 2048));
    }

    #[test]
    fn lsn_offset_skips_headers_and_wraps() {
        let g = geometry();
        let hdr = LOG_FILE_HDR_SIZE as u64;
        let data = g.file_size - hdr;
        let base = |lsn| g.calc_lsn_offset(lsn, LOG_START_LSN, hdr);
        // Last data byte of file 0, then first data byte of file 1.
        assert_eq!(base(LOG_START_LSN + data - 1), g.file_size - 1);
        assert_eq!(base(LOG_START_LSN + data), g.file_size + hdr);
        // Wrap back to file 0 after the whole capacity.
        assert_eq!(base(LOG_START_LSN + g.capacity()), hdr);
        // An LSN before the group LSN maps backwards around the ring.
        assert_eq!(base(LOG_START_LSN - 1), 2 * g.file_size - 1);
        // size/real offsets are inverse on data bytes.
        for real in [hdr, hdr + 5, g.file_size + hdr, 2 * g.file_size - 1] {
            assert_eq!(g.calc_real_offset(g.calc_size_offset(real)), real);
        }
    }

    #[test]
    fn lsn_offset_is_relative_to_any_group_anchor() {
        let g = geometry();
        let hdr = LOG_FILE_HDR_SIZE as u64;
        let anchor_lsn = LOG_START_LSN + 3 * g.file_size;
        let anchor_off = g.calc_lsn_offset(anchor_lsn, LOG_START_LSN, hdr);
        for lsn in [LOG_START_LSN, anchor_lsn + 12345, anchor_lsn - 999] {
            assert_eq!(
                g.calc_lsn_offset(lsn, anchor_lsn, anchor_off),
                g.calc_lsn_offset(lsn, LOG_START_LSN, hdr),
                "lsn {lsn}"
            );
        }
    }

    #[test]
    fn file_header_bytes() {
        let mut b = [0u8; LOG_BLOCK_SIZE];
        log_file_header_write(&mut b, 0, 0x1_0000_2000);
        assert_eq!(&b[..20], b"\0\0\0\0\0\0\0\x01\0\0\x20\0\0\0\0\0    ");
        assert!(b[20..].iter().all(|&x| x == 0));
        let h = LogFileHeader::parse(&b);
        assert_eq!(h.start_lsn, 0x1_0000_2000);
        assert_eq!(h.group_id, 0);
        assert!(!h.created_by_hot_backup());
    }

    #[test]
    fn checkpoint_round_trip_and_checksums() {
        let cp = Checkpoint::new(7, 0x0123_4567_89AB, 0x00AB_CDEF, 0x60000, 9);
        let mut b = [0u8; LOG_BLOCK_SIZE];
        cp.write(&mut b);
        assert_eq!(Checkpoint::parse(&b), Ok(cp));
        assert_eq!(cp.slot_offset(), LOG_CHECKPOINT_2);
        assert_eq!(cp.valid_fsp_free_limit(), Some(9));
        assert!(b[LOG_CHECKPOINT_SIZE..].iter().all(|&x| x == 0));
        // The archived LSN is all ones; the group array all zeros.
        assert_eq!(&b[24..32], &[0xFF; 8]);
        assert!(b[32..288].iter().all(|&x| x == 0));
        // The free limit and magic are not covered by the checksums.
        let mut c = b;
        c[LOG_CHECKPOINT_FSP_FREE_LIMIT] ^= 1;
        assert!(Checkpoint::parse(&c).is_ok());
        let mut c = b;
        c[3] ^= 1;
        assert_eq!(Checkpoint::parse(&c), Err(CheckpointError::Checksum1));
        let mut c = b;
        c[LOG_CHECKPOINT_CHECKSUM_2] ^= 1;
        assert_eq!(Checkpoint::parse(&c), Err(CheckpointError::Checksum2));
    }

    /// The expected bytes are those the code wrote before the fields were
    /// accessed through [`LogFileHeaderBlock`]. The other bytes stay.
    #[test]
    fn file_header_bytes_are_unchanged() {
        let mut b = [0xAA; LOG_BLOCK_SIZE];
        log_file_header_write(&mut b, 0x0102_0304, 0x1122_3344_5566_7788);
        let mut want = [0xAA; LOG_BLOCK_SIZE];
        want[..12].copy_from_slice(&[
            1, 2, 3, 4, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
        ]);
        want[16..20].copy_from_slice(b"    ");
        assert_eq!(b, want);
        let h = LogFileHeader::parse(&b);
        assert_eq!((h.group_id, h.file_no), (0x0102_0304, 0xAAAA_AAAA));
        assert_eq!(h.created_by, want[16..48]);
    }

    /// The expected bytes are those the code wrote before the fields were
    /// accessed through [`CheckpointBlock`]. The bytes after them stay.
    #[test]
    fn checkpoint_bytes_are_unchanged() {
        let cp = Checkpoint {
            no: 0x0102_0304_0506_0708,
            lsn: 0x1112_1314_1516_1718,
            offset: 0x2122_2324,
            log_buf_size: 0x3132_3334,
            archived_lsn: 0x4142_4344_4546_4748,
            fsp_free_limit: 0x5152_5354,
            fsp_magic_n: LOG_CHECKPOINT_FSP_MAGIC_N_VAL,
        };
        let mut b = [0xAA; LOG_BLOCK_SIZE];
        cp.write(&mut b);
        let mut want = [0xAA; LOG_BLOCK_SIZE];
        want[..32].copy_from_slice(&[
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, // no
            0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, // lsn
            0x21, 0x22, 0x23, 0x24, // offset
            0x31, 0x32, 0x33, 0x34, // log_buf_size
            0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, // archived
        ]);
        want[32..288].fill(0);
        want[288..304].copy_from_slice(&[
            0x5B, 0x6F, 0x27, 0x30, // checksum_1
            0x4F, 0xE9, 0xF8, 0x69, // checksum_2
            0x51, 0x52, 0x53, 0x54, // fsp_free_limit
            0x55, 0xE7, 0x71, 0x8B, // fsp_magic_n
        ]);
        assert_eq!(b, want);
        assert_eq!(Checkpoint::parse(&b), Ok(cp));
        assert_eq!(
            Checkpoint::parse(&b[..LOG_BLOCK_SIZE - 1]),
            Err(CheckpointError::Truncated)
        );
    }

    #[test]
    fn max_checkpoint_picks_highest_valid_and_prefers_slot_2_on_tie() {
        let mut hdr = vec![0u8; LOG_FILE_HDR_SIZE];
        assert_eq!(recv_find_max_checkpoint(&hdr), None);
        let a = Checkpoint::new(4, 9000, 2048, 0, 0);
        let b = Checkpoint::new(5, 9100, 2148, 0, 0);
        a.write(&mut hdr[LOG_CHECKPOINT_1..LOG_CHECKPOINT_1 + 512]);
        b.write(&mut hdr[LOG_CHECKPOINT_2..LOG_CHECKPOINT_2 + 512]);
        assert_eq!(
            recv_find_max_checkpoint(&hdr),
            Some((b, LOG_CHECKPOINT_2))
        );
        hdr[LOG_CHECKPOINT_2 + 1] ^= 1;
        assert_eq!(
            recv_find_max_checkpoint(&hdr),
            Some((a, LOG_CHECKPOINT_1))
        );
        let c = Checkpoint::new(4, 9000, 2048, 0, 0);
        c.write(&mut hdr[LOG_CHECKPOINT_2..LOG_CHECKPOINT_2 + 512]);
        assert_eq!(
            recv_find_max_checkpoint(&hdr),
            Some((c, LOG_CHECKPOINT_2))
        );
    }
}
