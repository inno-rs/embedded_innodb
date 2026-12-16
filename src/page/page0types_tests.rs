#[cfg(test)]
mod tests {
    use crate::{
        innodb::innodb0types::{DbErr, PageId, UNIV_PAGE_SIZE},
        page::page0types::{Page, checked_range},
    };

    fn zeroed() -> Vec<u8> {
        vec![0u8; UNIV_PAGE_SIZE]
    }

    #[test]
    fn new_checked_rejects_wrong_length() {
        assert_eq!(
            Page::new_checked(vec![0u8; UNIV_PAGE_SIZE - 1]).unwrap_err(),
            DbErr::Corruption
        );
        assert_eq!(
            Page::new_checked(vec![0u8; UNIV_PAGE_SIZE + 1]).unwrap_err(),
            DbErr::Corruption
        );
        assert_eq!(Page::new_checked(&[][..]).unwrap_err(), DbErr::Corruption);
        assert!(Page::new_checked(zeroed()).is_ok());
    }

    #[test]
    fn fil_header_round_trip() {
        let mut page = Page::new_checked(zeroed()).unwrap();
        page.set_checksum(0x0102_0304);
        page.set_page_no(7);
        page.set_prev(6);
        page.set_next(8);
        page.set_lsn(0x1122_3344_5566_7788);
        page.set_page_type(17855);
        page.set_flush_lsn(0xAABB_CCDD_EEFF_0011);
        page.set_space_id(42);
        page.set_old_checksum(0xDEAD_BEEF);
        page.set_end_lsn_low(0x5566_7788);

        assert_eq!(page.checksum(), 0x0102_0304);
        assert_eq!(page.page_no(), 7);
        assert_eq!(page.prev(), 6);
        assert_eq!(page.next(), 8);
        assert_eq!(page.lsn(), 0x1122_3344_5566_7788);
        assert_eq!(page.page_type(), 17855);
        assert_eq!(page.flush_lsn(), 0xAABB_CCDD_EEFF_0011);
        assert_eq!(page.space_id(), 42);
        assert_eq!(page.page_id(), PageId { space_id: 42, page_no: 7 });
        assert_eq!(page.old_checksum(), 0xDEAD_BEEF);
        assert_eq!(page.end_lsn_low(), 0x5566_7788);
    }

    /// Byte layout of the FIL header and trailer against hand-computed
    /// big-endian vectors (ON_DISK.md section 2).
    #[test]
    fn fil_header_golden_bytes() {
        let mut page = Page::new_checked(zeroed()).unwrap();
        page.set_checksum(0x0102_0304);
        page.set_page_no(0x0A0B_0C0D);
        page.set_prev(0xFFFF_FFFF);
        page.set_next(0x0000_0102);
        page.set_lsn(0x0001_0203_0405_0607);
        page.set_page_type(0x45BF); // FIL_PAGE_INDEX = 17855
        page.set_flush_lsn(0x1011_1213_1415_1617);
        page.set_space_id(0x2122_2324);
        page.set_old_checksum(0x3132_3334);
        page.set_end_lsn_low(0x0405_0607);

        let b = page.as_bytes();
        assert_eq!(&b[0..4], &[1, 2, 3, 4]);
        assert_eq!(&b[4..8], &[0x0A, 0x0B, 0x0C, 0x0D]);
        assert_eq!(&b[8..12], &[0xFF; 4]);
        assert_eq!(&b[12..16], &[0, 0, 1, 2]);
        assert_eq!(&b[16..24], &[0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(&b[24..26], &[0x45, 0xBF]);
        assert_eq!(
            &b[26..34],
            &[0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17]
        );
        assert_eq!(&b[34..38], &[0x21, 0x22, 0x23, 0x24]);
        assert_eq!(
            &b[UNIV_PAGE_SIZE - 8..],
            &[0x31, 0x32, 0x33, 0x34, 4, 5, 6, 7]
        );
        // Nothing else was touched.
        assert!(b[38..UNIV_PAGE_SIZE - 8].iter().all(|&x| x == 0));
    }

    #[test]
    fn checked_access_errors_instead_of_panicking() {
        let mut page = Page::new_checked(zeroed()).unwrap();
        assert_eq!(page.u32_at(UNIV_PAGE_SIZE - 3), Err(DbErr::Corruption));
        assert_eq!(page.u16_at(usize::MAX), Err(DbErr::Corruption));
        assert_eq!(page.u64_at(UNIV_PAGE_SIZE - 8), Ok(0));
        assert!(page.slice(UNIV_PAGE_SIZE, 1).is_err());
        assert!(page.slice(UNIV_PAGE_SIZE, 0).is_ok());
        assert_eq!(
            page.write_u32(UNIV_PAGE_SIZE - 2, 1),
            Err(DbErr::Corruption)
        );
        assert_eq!(
            page.write_bytes(UNIV_PAGE_SIZE - 1, &[1, 2]),
            Err(DbErr::Corruption)
        );
        page.write_u16(100, 0xBEEF).unwrap();
        assert_eq!(&page.as_bytes()[100..102], &[0xBE, 0xEF]);
        assert_eq!(page.u16_at(100), Ok(0xBEEF));
        page.write_u64(200, 0x0102_0304_0506_0708).unwrap();
        assert_eq!(page.u64_at(200), Ok(0x0102_0304_0506_0708));
        assert_eq!(checked_range(10, usize::MAX, 2), Err(DbErr::Corruption));
    }

    #[test]
    fn views_over_borrowed_slices() {
        let mut buf = zeroed();
        {
            let mut page = Page::new_checked(&mut buf[..]).unwrap();
            page.set_next(99);
        }
        let page = Page::new_checked(&buf[..]).unwrap();
        assert_eq!(page.next(), 99);
        // A read-only view has no setters: `page.set_next(1)` would not
        // compile here.
        assert_eq!(page.into_inner().len(), UNIV_PAGE_SIZE);
    }
}
