//! The 512-byte redo log block: header, trailer and checksum.
//!
//! Every function takes the block as a slice that starts at the block and
//! is at least [`LOG_BLOCK_SIZE`] bytes long (it panics otherwise, like any
//! out-of-bounds slice access: callers always hold whole blocks).
//!
//! ref: include/log0log.ic `log_block_*`, log/log0recv.c
//! `log_block_checksum_is_ok_or_old_format`.

use crate::{
    innodb::innodb0types::Lsn,
    log::log0types::{
        LOG_BLOCK_FLUSH_BIT_MASK, LOG_BLOCK_HDR_SIZE, LOG_BLOCK_SIZE,
        LOG_BLOCK_TRL_SIZE, LogBlock,
    },
};

/// The block number of the block that contains `lsn`: `> 0` and `<= 1G`.
///
/// ref: include/log0log.ic `log_block_convert_lsn_to_no`.
#[inline]
pub const fn log_block_convert_lsn_to_no(lsn: Lsn) -> u32 {
    (((lsn / LOG_BLOCK_SIZE as Lsn) & 0x3FFF_FFFF) as u32) + 1
}

/// Whether the flush bit is set.
pub fn log_block_get_flush_bit(block: &[u8]) -> bool {
    LogBlock::of(block).hdr_no.get() & LOG_BLOCK_FLUSH_BIT_MASK != 0
}

/// Set or clear the flush bit.
pub fn log_block_set_flush_bit(block: &mut [u8], val: bool) {
    let hdr_no = &mut LogBlock::of_mut(block).hdr_no;
    let field = if val {
        hdr_no.get() | LOG_BLOCK_FLUSH_BIT_MASK
    } else {
        hdr_no.get() & !LOG_BLOCK_FLUSH_BIT_MASK
    };
    hdr_no.set(field);
}

/// The block number, without the flush bit.
pub fn log_block_get_hdr_no(block: &[u8]) -> u32 {
    LogBlock::of(block).hdr_no.get() & !LOG_BLOCK_FLUSH_BIT_MASK
}

/// Set the block number (this clears the flush bit).
pub fn log_block_set_hdr_no(block: &mut [u8], n: u32) {
    debug_assert!(n > 0 && n < LOG_BLOCK_FLUSH_BIT_MASK);
    LogBlock::of_mut(block).hdr_no.set(n);
}

/// Bytes used in the block, header included (512 when full).
pub fn log_block_get_data_len(block: &[u8]) -> usize {
    LogBlock::of(block).data_len.get() as usize
}

/// Set the data length.
pub fn log_block_set_data_len(block: &mut [u8], len: usize) {
    LogBlock::of_mut(block).data_len.set(len as u16);
}

/// Offset of the first mtr record group starting in this block, or 0.
pub fn log_block_get_first_rec_group(block: &[u8]) -> usize {
    LogBlock::of(block).first_rec_group.get() as usize
}

/// Set the first record group offset.
pub fn log_block_set_first_rec_group(block: &mut [u8], offset: usize) {
    LogBlock::of_mut(block).first_rec_group.set(offset as u16);
}

/// The low 4 bytes of the checkpoint number stored in the header.
pub fn log_block_get_checkpoint_no(block: &[u8]) -> u32 {
    LogBlock::of(block).checkpoint_no.get()
}

/// Store the low 4 bytes of `no`.
pub fn log_block_set_checkpoint_no(block: &mut [u8], no: u64) {
    LogBlock::of_mut(block).checkpoint_no.set(no as u32);
}

/// The block checksum: a shift-and-add sum over the first 508 bytes.
///
/// The reference sums in a 64-bit `ulint`; `sum &= 0x7FFFFFFF` before every
/// addition discards the bits a 32-bit sum would lose, and the final
/// additions (shift 7 for byte 507) cannot carry past bit 31, so wrapping
/// `u32` arithmetic yields the reference value exactly.
///
/// ref: include/log0log.ic `log_block_calc_checksum`.
pub fn log_block_calc_checksum(block: &[u8]) -> u32 {
    let mut sum: u32 = 1;
    let mut sh: u32 = 0;
    for &b in &block[..LOG_BLOCK_SIZE - LOG_BLOCK_TRL_SIZE] {
        let b = b as u32;
        sum &= 0x7FFF_FFFF;
        sum = sum.wrapping_add(b).wrapping_add(b << sh);
        sh += 1;
        if sh > 24 {
            sh = 0;
        }
    }
    sum
}

/// The checksum stored in the trailer.
pub fn log_block_get_checksum(block: &[u8]) -> u32 {
    LogBlock::of(block).checksum.get()
}

/// Store `checksum` in the trailer.
pub fn log_block_set_checksum(block: &mut [u8], checksum: u32) {
    LogBlock::of_mut(block).checksum.set(checksum);
}

/// Compute and store the checksum.
///
/// ref: log/log0log.c `log_block_store_checksum`.
pub fn log_block_store_checksum(block: &mut [u8]) {
    let checksum = log_block_calc_checksum(block);
    log_block_set_checksum(block, checksum);
}

/// Initialize a block header for the block containing `lsn`: block number,
/// data length = header size, no first record group.
///
/// ref: include/log0log.ic `log_block_init`.
pub fn log_block_init(block: &mut [u8], lsn: Lsn) {
    log_block_set_hdr_no(block, log_block_convert_lsn_to_no(lsn));
    log_block_set_data_len(block, LOG_BLOCK_HDR_SIZE);
    log_block_set_first_rec_group(block, 0);
}

/// Whether the stored checksum is valid, or the block is in the format of
/// InnoDB < 3.23.52, where the trailer held the block number.
///
/// ref: log/log0recv.c `log_block_checksum_is_ok_or_old_format`.
pub fn log_block_checksum_is_ok_or_old_format(block: &[u8]) -> bool {
    let stored = log_block_get_checksum(block);
    log_block_calc_checksum(block) == stored
        || log_block_get_hdr_no(block) == stored
}

#[cfg(test)]
mod tests {
    use super::*;

    // Golden values from the compiled 1.0.6 `log_block_calc_checksum` and
    // `log_block_convert_lsn_to_no` (include/log0log.ic).
    #[test]
    fn checksum_matches_reference() {
        let mut blk = [0u8; LOG_BLOCK_SIZE];
        assert_eq!(log_block_calc_checksum(&blk), 1);
        blk.fill(0xFF);
        assert_eq!(log_block_calc_checksum(&blk), 0x5802_E41A);
        for (i, b) in blk.iter_mut().enumerate() {
            *b = (i * 7 + 3) as u8;
        }
        assert_eq!(log_block_calc_checksum(&blk), 0x1157_1F94);
        log_block_store_checksum(&mut blk);
        assert_eq!(&blk[508..], &0x1157_1F94u32.to_be_bytes());
        assert!(log_block_checksum_is_ok_or_old_format(&blk));
        blk[100] ^= 1;
        assert!(!log_block_checksum_is_ok_or_old_format(&blk));
        // Old format: the trailer holds the block number.
        log_block_set_hdr_no(&mut blk, 77);
        log_block_set_checksum(&mut blk, 77);
        assert!(log_block_checksum_is_ok_or_old_format(&blk));
    }

    #[test]
    fn lsn_to_block_no_matches_reference() {
        assert_eq!(log_block_convert_lsn_to_no(8192), 0x11);
        assert_eq!(log_block_convert_lsn_to_no(0x12_3456_7890), 0x091A_2B3D);
        assert_eq!(log_block_convert_lsn_to_no(0), 1);
    }

    #[test]
    fn header_fields_are_big_endian_and_disjoint() {
        let mut blk = [0u8; LOG_BLOCK_SIZE];
        log_block_init(&mut blk, 8192 + 100);
        log_block_set_flush_bit(&mut blk, true);
        log_block_set_data_len(&mut blk, 0x1FF);
        log_block_set_first_rec_group(&mut blk, 0x0C);
        log_block_set_checkpoint_no(&mut blk, 0x1_0000_0002);
        assert_eq!(
            &blk[..12],
            &[0x80, 0, 0, 0x11, 1, 0xFF, 0, 0x0C, 0, 0, 0, 2]
        );
        assert!(log_block_get_flush_bit(&blk));
        assert_eq!(log_block_get_hdr_no(&blk), 0x11);
        assert_eq!(log_block_get_data_len(&blk), 0x1FF);
        assert_eq!(log_block_get_first_rec_group(&blk), 12);
        assert_eq!(log_block_get_checkpoint_no(&blk), 2);
        log_block_set_flush_bit(&mut blk, false);
        assert_eq!(&blk[..4], &[0, 0, 0, 0x11]);
    }

    /// The expected bytes are those the code wrote before the fields were
    /// accessed through [`LogBlock`].
    #[test]
    fn block_bytes_are_unchanged() {
        let data: Vec<u8> =
            (0..LOG_BLOCK_SIZE).map(|i| (i * 7) as u8).collect();
        // One block with a neighbour on each side.
        let mut buf = [&data[..], &data, &data].concat();
        let blk = &mut buf[LOG_BLOCK_SIZE..];
        log_block_init(blk, 0x12_3456_7890);
        log_block_set_flush_bit(blk, true);
        log_block_set_data_len(blk, 0x1F3);
        log_block_set_first_rec_group(blk, 0x10C);
        log_block_set_checkpoint_no(blk, 0x5_0102_0304);
        log_block_store_checksum(blk);
        let mut want = data.clone();
        want[..12].copy_from_slice(&[
            0x89, 0x1A, 0x2B, 0x3D, 0x01, 0xF3, 0x01, 0x0C, 1, 2, 3, 4,
        ]);
        want[508..].copy_from_slice(&[0x41, 0x53, 0x2B, 0x1A]);
        assert_eq!(buf, [&data[..], &want, &data].concat());
    }
}
