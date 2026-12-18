#[cfg(test)]
mod tests {
    use crate::{
        fil::fil0types::{FIL_PAGE_OFFSET, FIL_PAGE_SPACE_ID},
        innodb::innodb0types::UNIV_PAGE_SIZE,
        mach::mach0data::{mach_parse_compressed, mach_write_to_4},
        mtr::{
            mtr0log::MLog,
            mtr0mtr::Mtr,
            mtr0types::{MlogType, MtrLogMode},
        },
        page::page0types::Page,
    };

    fn make_page() -> (Vec<u8>, Page<Vec<u8>>) {
        // allocate a fresh backing Vec
        let mut backing = vec![0u8; UNIV_PAGE_SIZE];
        // wrap its buffer pointer in our Page type
        let space_offset = FIL_PAGE_SPACE_ID;
        let page_offset = FIL_PAGE_OFFSET;
        mach_write_to_4(&mut backing[space_offset..], 0);
        mach_write_to_4(&mut backing[page_offset..], 0);
        let page = Page::new_checked(backing.clone()).unwrap();
        (backing, page)
    }

    fn setup() -> (MLog, Vec<u8>, Page<Vec<u8>>) {
        let (backing, page) = make_page();
        let mlog = MLog::new();
        (mlog, backing, page)
    }

    #[test]
    fn test_mlog_write_u32_1byte() {
        let (mut mlog, backing, mut page) = setup();
        let offset = 128;
        let val = 0xAB;

        mlog.mlog_write_u32(
            &mut page,
            offset,
            val,
            MlogType::MLog1Byte,
            MtrLogMode::MtrLogModeAll,
        );

        // in-page byte (always little-endian at page)
        let frame = page.as_bytes();
        assert_eq!(frame[offset], val as u8);

        // parse the log: [type][space varint][page_no varint][offset(2B BE)][value(4B BE)]
        let buf = &mlog.buf;
        assert_eq!(buf[0], MlogType::MLog1Byte as u8);

        // skip type + two varints:
        let (space, n1) = mach_parse_compressed(&buf[1..]).unwrap();
        let (pageno, n2) = mach_parse_compressed(&buf[1 + n1..]).unwrap();
        assert_eq!(space, 0);
        assert_eq!(pageno, 0);

        let pos = 1 + n1 + n2;
        let got_off = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        // The value is compressed (ref: mlog_write_ulint).
        let (got_val, n) = mach_parse_compressed(&buf[pos + 2..]).unwrap();

        assert_eq!(got_off, offset);
        assert_eq!(got_val, val);
        assert_eq!(buf.len(), pos + 2 + n);
    }

    #[test]
    fn test_mlog_write_u32_2bytes_and_4bytes() {
        for &(offset, val, mlog_type) in &[
            (10, 0xBEEF_u32, MlogType::MLog2Bytes),
            (20, 0xDEAD_BEEF_u32, MlogType::MLog4Bytes),
        ] {
            let (mut mlog, backing, mut page) = setup();
            mlog.mlog_write_u32(
                &mut page,
                offset,
                val,
                mlog_type,
                MtrLogMode::MtrLogModeAll,
            );

            // figure out how many bytes we wrote
            let width = match mlog_type {
                MlogType::MLog1Byte => 1,
                MlogType::MLog2Bytes => 2,
                MlogType::MLog4Bytes => 4,
                _ => unreachable!(),
            };

            // in-page update (little-endian)
            let frame = page.as_bytes();
            let slice = &frame[offset..offset + width];
            let live = match mlog_type {
                MlogType::MLog2Bytes => {
                    u16::from_be_bytes(slice.try_into().unwrap()) as u32
                }
                MlogType::MLog4Bytes => {
                    u32::from_be_bytes(slice.try_into().unwrap())
                }
                _ => unreachable!(),
            };
            assert_eq!(live, val);

            // now inspect the redo-log header+body
            let buf = &mlog.buf;
            assert_eq!(buf[0], mlog_type as u8);
            let (space, n1) = mach_parse_compressed(&buf[1..]).unwrap();
            let (pageno, n2) = mach_parse_compressed(&buf[1 + n1..]).unwrap();
            assert_eq!(space, 0);
            assert_eq!(pageno, 0);

            let pos = 1 + n1 + n2;
            let got_off =
                u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
            let (got_val, n) = mach_parse_compressed(&buf[pos + 2..]).unwrap();
            assert_eq!(buf.len(), pos + 2 + n);
            assert_eq!(got_off, offset);
            assert_eq!(got_val, val);
        }
    }

    #[test]
    fn test_mlog_write_uint64() {
        let (mut mlog, _, mut page) = setup();
        let offset = 16;
        let val: u64 = 0x1122_3344_5566_7788;

        mlog.mlog_write_uint64(
            &mut page,
            offset,
            val,
            MtrLogMode::MtrLogModeAll,
        );

        // parse header
        let buf = &mlog.buf;
        assert_eq!(buf[0], MlogType::MLog8Bytes as u8);
        let (space, n1) = mach_parse_compressed(&buf[1..]).unwrap();
        let (page_no, n2) = mach_parse_compressed(&buf[1 + n1..]).unwrap();
        assert_eq!(space, 0);
        assert_eq!(page_no, 0);

        let mut pos = 1 + n1 + n2;
        let off = u16::from_be_bytes([buf[pos], buf[pos + 1]]) as usize;
        assert_eq!(off, offset);
        pos += 2;

        // now compressed-high + low‐32
        let (high, hsize) = mach_parse_compressed(&buf[pos..]).unwrap();
        assert_eq!(high as u64, val >> 32);
        pos += hsize;

        let low =
            u32::from_be_bytes(buf[pos..pos + 4].try_into().unwrap()) as u64;
        assert_eq!(low, val & 0xFFFF_FFFF);
        pos += 4;

        assert_eq!(pos, buf.len());
    }

    #[test]
    fn test_mlog_write_and_parse_string_roundtrip() {
        let (mut mlog, backing, mut page) = setup();
        let offset = 13;
        let data = b"InnoDB";

        // write + log
        mlog.mlog_write_string(
            &mut page,
            offset,
            data,
            MtrLogMode::MtrLogModeAll,
        );

        // grab a copy of the bytes we need
        let full = mlog.buf.clone();
        let (space, n1) = mach_parse_compressed(&full[1..]).unwrap();
        let (pageno, n2) = mach_parse_compressed(&full[1 + n1..]).unwrap();
        let pos = 1 + n1 + n2;
        let slice_len = 4 + data.len();
        let slice = full[pos..pos + slice_len].to_vec();

        // now we can call the &mut method without any conflicting borrows
        let mut apply = backing.clone();
        let rem = mlog.mlog_parse_string(&slice, Some(&mut apply)).unwrap();
        assert!(rem.is_empty());
        assert_eq!(&apply[offset..offset + data.len()], data);
    }

    #[test]
    fn test_open_and_write_index_nonzero() {
        let (mut mlog, _backing, page) = setup();
        // request 5‐byte payload
        let size = 5;
        let payload = mlog
            .mlog_open_and_write_index(
                &page,
                MlogType::MLogWriteString,
                None,
                size,
                MtrLogMode::MtrLogModeAll,
            )
            .expect("should get a payload slice");
        assert_eq!(payload.len(), size);

        // fill it
        for (i, b) in payload.iter_mut().enumerate() {
            *b = (i as u8) + 1;
        }

        // now inspect the log buffer
        let buf = &mlog.buf;
        // first byte = record type
        assert_eq!(buf[0], MlogType::MLogWriteString as u8);

        // skip two varints: space_id + page_no
        let (space, n1) = mach_parse_compressed(&buf[1..]).unwrap();
        let (pageno, n2) = mach_parse_compressed(&buf[1 + n1..]).unwrap();
        assert_eq!(space, 0);
        assert_eq!(pageno, 0);

        let start = 1 + n1 + n2;
        // payload should appear immediately after header
        assert_eq!(&buf[start..start + size], &[1, 2, 3, 4, 5]);
        assert_eq!(buf.len(), start + size);
    }

    /// A compact record carries the index description; the bytes parse
    /// back as the same record.
    #[test]
    fn test_open_and_write_index_compact() {
        use crate::log::log0recv::{IndexDesc, MlogBody, recv_parse_log_rec};
        let (mut mlog, _backing, page) = setup();
        let desc = IndexDesc {
            n_uniq: 1,
            fields: vec![0x8004, 0x8006, 0x8007, 0x7FFF],
        };
        let body = mlog
            .mlog_open_and_write_index(
                &page,
                MlogType::MLogCompRecDelete,
                Some(&desc),
                2,
                MtrLogMode::MtrLogModeAll,
            )
            .expect("logging on");
        body.copy_from_slice(&120u16.to_be_bytes());
        let (rec, len) = recv_parse_log_rec(&mlog.buf).unwrap();
        assert_eq!(len, mlog.buf.len());
        assert_eq!(
            rec.body,
            MlogBody::RecDelete { index: Some(desc), offset: 120 }
        );
    }

    #[test]
    fn test_initial_fast_header() {
        let (mut mlog, _, page) = setup();
        let start = 0;
        let after = mlog.mlog_write_initial_log_record_fast(
            &page,
            MlogType::MLog4Bytes,
            start,
        );
        // type + two varints(0)
        assert_eq!(mlog.buf[0], MlogType::MLog4Bytes as u8);
        assert_eq!(mach_parse_compressed(&mlog.buf[1..]).unwrap().0, 0);
        assert_eq!(mach_parse_compressed(&mlog.buf[2..]).unwrap().0, 0);
        assert_eq!(after, 3);
    }

    #[test]
    fn test_mlog_catenate_string_disabled() {
        let mut mlog = MLog::new();
        let page = vec![10u8, 20, 30, 40, 50];
        let mtr = Mtr::new(); // default is MTR_LOG_NONE

        // Try to catenate bytes 1..4 from page into log
        mlog.mlog_catenate_string(&page, 1, 3, MtrLogMode::MtrLogNone);
        // Since logging was disabled, buf must still be empty
        assert!(mlog.buf.is_empty());
    }

    #[test]
    fn test_mlog_catenate_string_enabled() {
        let mut mlog = MLog::new();
        let page = vec![10u8, 20, 30, 40, 50];

        // Append 3 bytes starting at offset=1
        mlog.mlog_catenate_string(&page, 1, 3, MtrLogMode::MtrLogModeAll);

        // Should have appended exactly [20,30,40]
        assert_eq!(mlog.buf, vec![20u8, 30, 40]);

        // If we do it again, it concatenates again
        mlog.mlog_catenate_string(&page, 2, 2, MtrLogMode::MtrLogModeAll);
        assert_eq!(mlog.buf, vec![20u8, 30, 40, 30, 40]);
    }

    /// Every writer's bytes parse back with the redo parser, and the page
    /// number (not the space id) is in the header (ON_DISK.md section 10
    /// row 13).
    #[test]
    fn writers_emit_parseable_records_with_page_no() {
        use crate::log::log0recv::{MlogBody, recv_parse_log_rec};
        let mut backing = vec![0u8; UNIV_PAGE_SIZE];
        mach_write_to_4(&mut backing[FIL_PAGE_SPACE_ID..], 7);
        mach_write_to_4(&mut backing[FIL_PAGE_OFFSET..], 300);
        let mut page = Page::new_checked(backing).unwrap();
        let mut mlog = MLog::new();
        let all = MtrLogMode::MtrLogModeAll;
        mlog.mlog_write_u32(
            &mut page,
            100,
            0xFFFF_FFFF,
            MlogType::MLog4Bytes,
            all,
        );
        mlog.mlog_write_uint64(&mut page, 200, 1 << 40, all);
        mlog.mlog_write_string(&mut page, 300, b"xyz", all);
        let mut pos = 0;
        let mut bodies = Vec::new();
        while pos < mlog.buf.len() {
            let (r, len) = recv_parse_log_rec(&mlog.buf[pos..]).unwrap();
            assert_eq!((r.space, r.page_no), (7, 300));
            bodies.push(r.body);
            pos += len;
        }
        assert_eq!(
            bodies,
            [
                MlogBody::NBytes { offset: 100, value: 0xFFFF_FFFF },
                MlogBody::EightBytes { offset: 200, value: 1 << 40 },
                MlogBody::WriteString { offset: 300, data: b"xyz".to_vec() },
            ]
        );
    }

    /// ref: mtr_log_reserve_and_write: one record gets the single-record
    /// flag, several get MLOG_MULTI_REC_END (ON_DISK.md section 10 row 15).
    #[test]
    fn commit_closes_record_group_like_reference() {
        use crate::log::log0recv::recv_parse_mtr_group;
        let (_, _, mut page) = setup();
        let mut mtr = Mtr::new();
        mtr.start();
        mtr.write_u32(&mut page, 40, 9, MlogType::MLog4Bytes);
        let g = recv_parse_mtr_group(mtr.close_log_group()).unwrap();
        assert_eq!(g.records.len(), 1);
        assert!(g.records[0].single_rec);

        let mut mtr = Mtr::new();
        mtr.start();
        mtr.write_u32(&mut page, 40, 9, MlogType::MLog4Bytes);
        mtr.write_u32(&mut page, 44, 10, MlogType::MLog2Bytes);
        let bytes = mtr.close_log_group().to_vec();
        assert_eq!(*bytes.last().unwrap(), MlogType::MLogMultiRecEnd as u8);
        let g = recv_parse_mtr_group(&bytes).unwrap();
        assert_eq!(g.records.len(), 3);
        assert_eq!(g.len, bytes.len());
    }
}
