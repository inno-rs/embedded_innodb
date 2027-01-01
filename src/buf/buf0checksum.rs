//! Page checksums, write-time stamping and read-time corruption checks for
//! uncompressed pages, byte-compatible with Embedded InnoDB 1.0.6.
//!
//! Layout (all integers big-endian, see `docs/compat/ON_DISK.md` §2):
//!
//! | Offset          | Size | Content                                    |
//! |-----------------|------|--------------------------------------------|
//! | 0               | 4    | new-formula checksum (or magic, or 0)      |
//! | 16              | 8    | `FIL_PAGE_LSN`, newest modification LSN    |
//! | 16376           | 4    | old-formula checksum (or magic)            |
//! | 16380           | 4    | low 32 bits of `FIL_PAGE_LSN`              |
//!
//! * new checksum = `fold(page[4..26]) + fold(page[38..16376])` (wrapping),
//!   i.e. everything except the checksum itself, `FIL_PAGE_FILE_FLUSH_LSN`,
//!   the space id and the 8-byte trailer;
//! * old checksum = `fold(page[0..26])`, which covers the new checksum, so
//!   the new checksum must be stored first.
//!
//! where `fold` is [`ut_fold_binary`]. For the long part,
//! [`ut_fold_binary_long`] gives the same value in less time.

use std::fmt;

use crate::{
    fil::fil0types::{
        FIL_PAGE_DATA, FIL_PAGE_END_LSN_OLD_CHKSUM, FIL_PAGE_FILE_FLUSH_LSN,
        FIL_PAGE_LSN, FIL_PAGE_OFFSET, FIL_PAGE_SPACE_OR_CHKSUM,
    },
    innodb::innodb0types::{Lsn, UNIV_PAGE_SIZE},
    mach::mach0data::{mach_read_from_4, mach_write_to_4, mach_write_to_8},
    ut::{
        ut0fold::ut_fold_binary_long,
        ut0rnd::{ut_fold_binary, ut_fold_binary_all},
    },
};

/// Value stored instead of a checksum when checksums are disabled.
///
/// ref: include/buf0buf.h `BUF_NO_CHECKSUM_MAGIC` (a 4-byte field value).
pub const BUF_NO_CHECKSUM_MAGIC: u32 = 0xDEAD_BEEF;

/// Offset of the old-formula checksum (start of the 8-byte trailer).
pub const FIL_PAGE_OLD_CHKSUM_OFFSET: usize =
    UNIV_PAGE_SIZE - FIL_PAGE_END_LSN_OLD_CHKSUM;

/// Offset of the low 32 bits of the LSN in the trailer.
pub const FIL_PAGE_END_LSN_LOW_OFFSET: usize = FIL_PAGE_OLD_CHKSUM_OFFSET + 4;

/// New-formula page checksum.
///
/// ref: buf/buf0buf.c `buf_calc_page_new_checksum`.
pub fn buf_calc_page_new_checksum(page: &[u8; UNIV_PAGE_SIZE]) -> u32 {
    ut_fold_binary(&page[FIL_PAGE_OFFSET..FIL_PAGE_FILE_FLUSH_LSN])
        .wrapping_add(ut_fold_binary_long(
            &page[FIL_PAGE_DATA..FIL_PAGE_OLD_CHKSUM_OFFSET],
        ))
}

/// [`buf_calc_page_new_checksum`] of several pages, in much less time than one
/// after the other.
fn buf_calc_page_new_checksums<const N: usize>(
    pages: [&[u8; UNIV_PAGE_SIZE]; N],
) -> [u32; N] {
    let of = |from, to| ut_fold_binary_all(pages.map(|p| &p[from..to]));
    let header = of(FIL_PAGE_OFFSET, FIL_PAGE_FILE_FLUSH_LSN);
    let body = of(FIL_PAGE_DATA, FIL_PAGE_OLD_CHKSUM_OFFSET);
    std::array::from_fn(|i| header[i].wrapping_add(body[i]))
}

/// Old-formula page checksum. Its input includes the new-formula checksum
/// field, which must therefore be written first.
///
/// ref: buf/buf0buf.c `buf_calc_page_old_checksum`.
pub fn buf_calc_page_old_checksum(page: &[u8; UNIV_PAGE_SIZE]) -> u32 {
    ut_fold_binary(&page[..FIL_PAGE_FILE_FLUSH_LSN])
}

/// Stamp the LSN and both checksums into `page` before it is written.
///
/// Order matters and follows the reference exactly:
/// 1. the LSN goes to offset 16 and to the whole 8-byte trailer;
/// 2. the new checksum (or magic) goes to offset 0;
/// 3. the old checksum (or magic) overwrites the trailer's first 4 bytes,
///    leaving the low half of the LSN in its last 4 bytes.
///
/// ref: buf/buf0flu.c `buf_flush_init_for_writing` (uncompressed branch).
pub fn buf_flush_init_for_writing(
    page: &mut [u8; UNIV_PAGE_SIZE],
    newest_lsn: Lsn,
    use_checksums: bool,
) {
    write_lsn(page, newest_lsn);
    let new = if use_checksums {
        buf_calc_page_new_checksum(page)
    } else {
        BUF_NO_CHECKSUM_MAGIC
    };
    write_checksums(page, new, use_checksums);
}

/// [`buf_flush_init_for_writing`] for several pages, each with its newest LSN.
/// This takes much less time than one after the other.
pub fn buf_flush_init_for_writing_all(
    pages: &mut [(&mut [u8; UNIV_PAGE_SIZE], Lsn)],
    use_checksums: bool,
) {
    /// So many checksums are computed at the same time.
    const AT_ONCE: usize = 8;
    for group in pages.chunks_mut(AT_ONCE) {
        if !use_checksums || group.len() < 3 {
            for (page, lsn) in group {
                buf_flush_init_for_writing(page, *lsn, use_checksums);
            }
            continue;
        }
        for (page, lsn) in group.iter_mut() {
            write_lsn(page, *lsn);
        }
        // The last group can be smaller. Then its last page fills it up, which
        // still takes less time than three single pages.
        let last = group.len() - 1;
        let all: [_; AT_ONCE] =
            std::array::from_fn(|i| &*group[i.min(last)].0);
        let new = buf_calc_page_new_checksums(all);
        for ((page, _), new) in group.iter_mut().zip(new) {
            write_checksums(page, new, true);
        }
    }
}

/// Step 1 of [`buf_flush_init_for_writing`].
fn write_lsn(page: &mut [u8; UNIV_PAGE_SIZE], newest_lsn: Lsn) {
    mach_write_to_8(&mut page[FIL_PAGE_LSN..], newest_lsn);
    mach_write_to_8(&mut page[FIL_PAGE_OLD_CHKSUM_OFFSET..], newest_lsn);
}

/// Steps 2 and 3 of [`buf_flush_init_for_writing`].
fn write_checksums(
    page: &mut [u8; UNIV_PAGE_SIZE],
    new: u32,
    use_checksums: bool,
) {
    mach_write_to_4(&mut page[FIL_PAGE_SPACE_OR_CHKSUM..], new);
    let old = if use_checksums {
        buf_calc_page_old_checksum(page)
    } else {
        BUF_NO_CHECKSUM_MAGIC
    };
    mach_write_to_4(&mut page[FIL_PAGE_OLD_CHKSUM_OFFSET..], old);
}

/// Why a page failed the corruption check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageCorruption {
    /// The low 32 bits of the LSN at offset 20 and in the trailer differ
    /// (typically a torn write).
    LsnMismatch {
        /// Low LSN half in the header.
        header: u32,
        /// Low LSN half in the trailer.
        trailer: u32,
    },
    /// The trailer field is neither the old checksum, the magic value, nor
    /// (for very old files) the high LSN half.
    OldChecksum {
        /// Stored value.
        stored: u32,
        /// Computed old-formula checksum.
        computed: u32,
    },
    /// The header field is neither the new checksum, the magic value, nor 0.
    NewChecksum {
        /// Stored value.
        stored: u32,
        /// Computed new-formula checksum.
        computed: u32,
    },
}

impl fmt::Display for PageCorruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LsnMismatch { header, trailer } => write!(
                f,
                "LSN low half mismatch: header {header:#010x}, trailer {trailer:#010x}"
            ),
            Self::OldChecksum { stored, computed } => write!(
                f,
                "old-formula checksum mismatch: stored {stored:#010x}, computed {computed:#010x}"
            ),
            Self::NewChecksum { stored, computed } => write!(
                f,
                "new-formula checksum mismatch: stored {stored:#010x}, computed {computed:#010x}"
            ),
        }
    }
}

/// Check an uncompressed page read from disk.
///
/// Returns the first failing rule, in the reference's order. When
/// `use_checksums` is false only the LSN consistency check applies.
///
/// ref: buf/buf0buf.c `buf_page_is_corrupted` (the LSN-in-the-future
/// warning is the log layer's business and is not reproduced here).
pub fn buf_page_check(
    page: &[u8; UNIV_PAGE_SIZE],
    use_checksums: bool,
) -> Result<(), PageCorruption> {
    let header = mach_read_from_4(&page[FIL_PAGE_LSN + 4..]);
    let trailer = mach_read_from_4(&page[FIL_PAGE_END_LSN_LOW_OFFSET..]);
    if header != trailer {
        return Err(PageCorruption::LsnMismatch { header, trailer });
    }

    if !use_checksums {
        return Ok(());
    }

    let stored = mach_read_from_4(&page[FIL_PAGE_OLD_CHKSUM_OFFSET..]);
    if stored != mach_read_from_4(&page[FIL_PAGE_LSN..])
        && stored != BUF_NO_CHECKSUM_MAGIC
    {
        let computed = buf_calc_page_old_checksum(page);
        if stored != computed {
            return Err(PageCorruption::OldChecksum { stored, computed });
        }
    }

    let stored = mach_read_from_4(&page[FIL_PAGE_SPACE_OR_CHKSUM..]);
    if stored != 0 && stored != BUF_NO_CHECKSUM_MAGIC {
        let computed = buf_calc_page_new_checksum(page);
        if stored != computed {
            return Err(PageCorruption::NewChecksum { stored, computed });
        }
    }

    Ok(())
}

/// `true` if the page is corrupt. ref: buf/buf0buf.c `buf_page_is_corrupted`.
pub fn buf_page_is_corrupted(
    page: &[u8; UNIV_PAGE_SIZE],
    use_checksums: bool,
) -> bool {
    buf_page_check(page, use_checksums).is_err()
}

#[cfg(test)]
mod tests {
    use rand::{Rng, RngCore, SeedableRng, rngs::StdRng};

    use super::*;

    fn page() -> Box<[u8; UNIV_PAGE_SIZE]> {
        Box::new([0u8; UNIV_PAGE_SIZE])
    }

    fn rd4(p: &[u8; UNIV_PAGE_SIZE], off: usize) -> u32 {
        u32::from_be_bytes(p[off..off + 4].try_into().unwrap())
    }

    // The expected values below were produced by an independent model of
    // the reference formulas (64-bit `ulint`, masked to 32 bits at the end).

    #[test]
    fn zero_page_lsn_zero() {
        let mut p = page();
        buf_flush_init_for_writing(&mut p, 0, true);
        assert_eq!(&p[0..4], &[0x5d, 0xef, 0xcc, 0x00]);
        assert_eq!(
            &p[UNIV_PAGE_SIZE - 8..],
            &[0xf0, 0xb0, 0x6e, 0x26, 0, 0, 0, 0]
        );
        assert_eq!(buf_page_check(&p, true), Ok(()));
    }

    #[test]
    fn patterned_page_with_lsn() {
        let mut p = page();
        for (i, b) in p.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        buf_flush_init_for_writing(&mut p, 0x0102_0304_0506_0708, true);
        assert_eq!(rd4(&p, 0), 0x4958_99d9);
        // LSN is big-endian in the header.
        assert_eq!(&p[16..24], &[1, 2, 3, 4, 5, 6, 7, 8]);
        // Old checksum, then the LSN low half (not overwritten).
        assert_eq!(rd4(&p, UNIV_PAGE_SIZE - 8), 0x2c4f_05da);
        assert_eq!(&p[UNIV_PAGE_SIZE - 4..], &[5, 6, 7, 8]);
        assert_eq!(buf_page_check(&p, true), Ok(()));
    }

    #[test]
    fn several_pages_are_stamped_like_single_ones() {
        let mut rng = StdRng::seed_from_u64(901);
        // A batch has up to 128 pages.
        for n in (0..=17).chain([63, 64, 127, 128]) {
            for use_checksums in [true, false] {
                let mut pages = vec![[0u8; UNIV_PAGE_SIZE]; n];
                for (i, page) in pages.iter_mut().enumerate() {
                    match i % 5 {
                        0 => page.fill(0xFF),
                        // One that is hardly filled.
                        1 => rng.fill_bytes(&mut page[..200]),
                        _ => rng.fill_bytes(page),
                    }
                }
                let lsns: Vec<Lsn> = (0..n).map(|_| rng.random()).collect();
                let mut want = pages.clone();
                for (page, &lsn) in want.iter_mut().zip(&lsns) {
                    buf_flush_init_for_writing(page, lsn, use_checksums);
                }
                let mut all: Vec<_> = pages.iter_mut().zip(lsns).collect();
                buf_flush_init_for_writing_all(&mut all, use_checksums);
                assert!(pages == want, "{n} pages, {use_checksums}");
            }
        }
    }

    #[test]
    fn all_ones_page() {
        let mut p = Box::new([0xFFu8; UNIV_PAGE_SIZE]);
        buf_flush_init_for_writing(&mut p, 0xDEAD_BEEF_CAFE_BABE, true);
        assert_eq!(rd4(&p, 0), 0xa482_2978);
        assert_eq!(
            &p[UNIV_PAGE_SIZE - 8..],
            &[0x2a, 0x79, 0x14, 0x55, 0xca, 0xfe, 0xba, 0xbe]
        );
    }

    #[test]
    fn new_checksum_ignores_excluded_ranges() {
        let mut p = page();
        let base = buf_calc_page_new_checksum(&p);
        // Checksum field, FLUSH_LSN, space id and trailer are excluded.
        for off in
            [0, 3, 26, 33, 34, 37, UNIV_PAGE_SIZE - 8, UNIV_PAGE_SIZE - 1]
        {
            p[off] = 0xAB;
            assert_eq!(buf_calc_page_new_checksum(&p), base, "offset {off}");
            p[off] = 0;
        }
        // Covered bytes change it.
        for off in [4, 25, 38, UNIV_PAGE_SIZE - 9] {
            p[off] = 0xAB;
            assert_ne!(buf_calc_page_new_checksum(&p), base, "offset {off}");
            p[off] = 0;
        }
    }

    #[test]
    fn old_checksum_covers_new_checksum_field() {
        let mut p = page();
        let base = buf_calc_page_old_checksum(&p);
        p[0] = 1;
        assert_ne!(buf_calc_page_old_checksum(&p), base);
        p[0] = 0;
        p[26] = 1; // outside [0, 26)
        assert_eq!(buf_calc_page_old_checksum(&p), base);
    }

    #[test]
    fn no_checksum_mode_writes_4_byte_magic_and_keeps_lsn() {
        let mut p = page();
        buf_flush_init_for_writing(&mut p, 0x1122_3344_5566_7788, false);
        assert_eq!(rd4(&p, 0), BUF_NO_CHECKSUM_MAGIC);
        assert_eq!(rd4(&p, UNIV_PAGE_SIZE - 8), BUF_NO_CHECKSUM_MAGIC);
        assert_eq!(&p[UNIV_PAGE_SIZE - 4..], &[0x55, 0x66, 0x77, 0x88]);
        assert_eq!(
            &p[16..24],
            &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]
        );
        assert_eq!(buf_page_check(&p, true), Ok(()));
        assert_eq!(buf_page_check(&p, false), Ok(()));
    }

    #[test]
    fn all_zero_page_is_accepted() {
        // A freshly extended file reads as zeros; the reference accepts it
        // (new field 0, old field equals the LSN high half 0).
        assert_eq!(buf_page_check(&page(), true), Ok(()));
    }

    #[test]
    fn torn_page_is_detected_by_lsn_mismatch() {
        let mut p = page();
        buf_flush_init_for_writing(&mut p, 42, true);
        p[UNIV_PAGE_SIZE - 1] ^= 1;
        assert!(matches!(
            buf_page_check(&p, true),
            Err(PageCorruption::LsnMismatch { .. })
        ));
        // Checked even with checksums disabled.
        assert!(buf_page_is_corrupted(&p, false));
    }

    #[test]
    fn body_corruption_is_detected_by_new_checksum() {
        let mut p = page();
        buf_flush_init_for_writing(&mut p, 7, true);
        p[1000] ^= 0x40;
        assert!(matches!(
            buf_page_check(&p, true),
            Err(PageCorruption::NewChecksum { .. })
        ));
        assert!(!buf_page_is_corrupted(&p, false));
    }

    #[test]
    fn header_corruption_is_detected_by_old_checksum() {
        let mut p = page();
        buf_flush_init_for_writing(&mut p, 7, true);
        p[FIL_PAGE_OFFSET] ^= 0x01;
        assert!(matches!(
            buf_page_check(&p, true),
            Err(PageCorruption::OldChecksum { .. })
        ));
    }

    #[test]
    fn legacy_trailer_holding_lsn_high_half_is_accepted() {
        // Very old files stored the full LSN in the trailer.
        let mut p = page();
        p[100] = 9;
        mach_write_to_8(&mut p[FIL_PAGE_LSN..], 0x0000_0005_0000_0006);
        mach_write_to_8(
            &mut p[FIL_PAGE_OLD_CHKSUM_OFFSET..],
            0x0000_0005_0000_0006,
        );
        // New field 0 (pre-4.0.14 stored the space id 0 there).
        assert_eq!(buf_page_check(&p, true), Ok(()));
    }
}
