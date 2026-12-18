#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use tracing::info;

    use crate::{
        dict::dict0types::Index,
        innodb::innodb0types::{DbErr, PageId, UNIV_PAGE_SIZE},
        page::page0page::page_rec_needs_ext,
        rem::rem0rec::*,
        tests::test0utils::{
            FieldType, OwningPage, create_dtuples, create_records,
        },
        ut::ut0ut::random_string_with_seed,
    };

    /// A zeroed buffer with room for a record header ending at the origin
    /// `REC_N_EXTRA_BYTES + 2 * MAX_TEST_FIELDS`.
    const MAX_TEST_FIELDS: usize = 8;
    const TEST_ORIGIN: usize = REC_N_EXTRA_BYTES + 2 * MAX_TEST_FIELDS;

    fn new_rec_buf() -> Vec<u8> {
        vec![0; TEST_ORIGIN + 64]
    }

    fn rec_mut(buf: &mut [u8]) -> Record<&mut [u8]> {
        Record::at(buf, TEST_ORIGIN).expect("origin fits")
    }

    /// Runs `f` on the first user record of `page`.
    fn with_first_rec<R>(
        page: &OwningPage,
        f: impl FnOnce(&Record<&[u8]>) -> R,
    ) -> R {
        page.with_page(|p| {
            let first = p.page_get_user_records()?[0];
            Ok(f(&p.rec(first)?))
        })
    }

    /// Runs `f` on every user record of `page`.
    fn for_each_rec(page: &OwningPage, mut f: impl FnMut(&Record<&[u8]>)) {
        page.with_page(|p| {
            for off in p.page_get_user_records()? {
                f(&p.rec(off)?);
            }
            Ok(())
        })
    }

    #[test]
    fn test_rec_set_n_fields() {
        let mut buf = new_rec_buf();
        let mut rec = rec_mut(&mut buf);

        for n_fields_val in (0..0xF).step_by(23) {
            info!("Setting n_fields to: {}", n_fields_val);
            info!("previous n_fields: {}", rec.rec_get_n_fields());

            rec.rec_set_n_fields(n_fields_val);
            let result = rec.rec_get_n_fields();

            assert_eq!(n_fields_val, result);
        }
    }

    #[test]
    fn test_rec_set_next_offs() {
        let mut buf = new_rec_buf();
        let mut rec = rec_mut(&mut buf);

        for next_offset_val in (0..UNIV_PAGE_SIZE).step_by(3453) {
            info!("previous next_offset: {}", rec.rec_get_next_offs());

            rec.rec_set_next_offs(next_offset_val);
            let result = rec.rec_get_next_offs();

            assert_eq!(next_offset_val, result);
        }
    }

    #[test]
    fn test_rec_set_info_bits() {
        let mut buf = new_rec_buf();
        let mut rec = rec_mut(&mut buf);

        let info_bits_val = rec.rec_get_info_bits() | REC_INFO_DELETED_FLAG;
        info!(
            "previous info_bits: {}, new info_bits: {}",
            rec.rec_get_info_bits(),
            info_bits_val
        );

        rec.rec_set_info_bits(info_bits_val);
        let result = rec.rec_get_info_bits();
        assert_eq!(info_bits_val, result);
    }

    #[test]
    fn test_rec_set_n_owned() {
        let mut buf = new_rec_buf();
        let mut rec = rec_mut(&mut buf);

        for n_owned_val in 0..0xF {
            info!("previous n_owned: {}", rec.rec_get_n_owned());

            rec.rec_set_n_owned(n_owned_val);
            let result = rec.rec_get_n_owned();
            assert_eq!(n_owned_val, result);
        }
    }

    #[test]
    fn test_rec_set_heap_no() {
        let mut buf = new_rec_buf();
        let mut rec = rec_mut(&mut buf);

        for heap_no_val in (0..8191).step_by(19) {
            info!("previous heap_no: {}", rec.rec_get_heap_no());

            rec.rec_set_heap_no(heap_no_val);
            let result = rec.rec_get_heap_no();
            assert_eq!(heap_no_val, result);
        }
    }

    #[test]
    fn test_linked_list_of_empty_page() {
        let owning_page = create_records(
            0,
            vec![
                FieldType::String(Some("Hello World 5".to_string())),
                FieldType::StringNullable,
            ],
        );

        owning_page.with_page(|page| {
            assert_eq!(page.page_n_get_recs(), 0);

            let infimum = page.rec(page.page_get_infimum_rec())?;
            let next = infimum.rec_get_next()?.unwrap();

            // There are no more elements after supremum.
            assert!(next.rec_get_next()?.is_none());

            let supremum = page.rec(page.page_get_supremum_rec())?;
            assert!(supremum.rec_get_next()?.is_none());

            assert_eq!(next, supremum);
            Ok(())
        });
    }

    #[test]
    fn test_linked_list_of_multiple_records() {
        let owning_page = create_records(
            10,
            vec![FieldType::String(Some("Hello World 4".to_string()))],
        );

        owning_page.with_page(|page| {
            assert_eq!(page.page_n_get_recs(), 10);

            let mut count = 0;
            let mut cur = Some(page.page_get_infimum_rec());
            assert!(page.page_rec_is_infimum(cur.unwrap()));
            while let Some(off) = cur {
                count += 1;
                cur = page.next(off)?;
            }

            // 10 + 2 (infimum & supremum)
            assert_eq!(count, 12);
            Ok(())
        });
    }

    #[test]
    fn test_rec_copy() {
        let mut src_buf = new_rec_buf();
        let mut dst_buf = new_rec_buf();

        let n_fields_val = 0;
        let info_bits_val = 32;
        let heap_no_val = 42;
        let n_owned_val = 7;
        let next_offs_val = 1234;

        {
            let mut src = rec_mut(&mut src_buf);
            src.rec_set_n_fields(n_fields_val);
            src.rec_set_info_bits(info_bits_val);
            src.rec_set_heap_no(heap_no_val);
            src.rec_set_n_owned(n_owned_val);
            src.rec_set_next_offs(next_offs_val);
            assert_eq!(src.rec_get_info_bits(), info_bits_val);
        }

        // Copy the fixed header so that the origins line up.
        let header = &src_buf[TEST_ORIGIN - REC_N_EXTRA_BYTES..TEST_ORIGIN];
        let mut dest = rec_mut(&mut dst_buf);
        dest.rec_copy_from(header, REC_N_EXTRA_BYTES).unwrap();

        assert_eq!(dest.rec_get_n_fields(), n_fields_val);
        assert_eq!(dest.rec_get_info_bits(), info_bits_val);
        assert_eq!(dest.rec_get_heap_no(), heap_no_val);
        assert_eq!(dest.rec_get_n_owned(), n_owned_val);
        assert_eq!(dest.rec_get_next_offs(), next_offs_val);
    }

    #[test]
    fn test_rec_field_external_short_format() {
        let owning_page = create_records(
            10,
            vec![FieldType::String(Some("Hello World 3".to_string()))],
        );
        for_each_rec(&owning_page, |rec| {
            assert!(rec.rec_get_1byte_offs_flag())
        });
    }

    #[test]
    fn test_rec_field_external_2byte_format() {
        // 128 data bytes: one more than REC_1BYTE_OFFS_LIMIT.
        let owning_page = create_records(
            10,
            vec![FieldType::String(Some(random_string_with_seed(128, 42)))],
        );
        for_each_rec(&owning_page, |rec| {
            assert!(!rec.rec_get_1byte_offs_flag())
        });
    }

    #[test]
    fn test_rec_get_converted_extra_size() {
        // No external field
        {
            let data_size = 10;
            let n_ext = 0;
            let n_fields = 10;
            let converted_size =
                rec_get_converted_extra_size(data_size, n_fields, n_ext);

            assert_eq!(converted_size, 16);
        }
        // 1 external field
        {
            let data_size = 10;
            let n_ext = 1;
            let n_fields = 10;
            let converted_size =
                rec_get_converted_extra_size(data_size, n_fields, n_ext);

            assert_eq!(converted_size, 26);
        }
        // 10 external fields
        {
            let data_size = 10;
            let n_ext = 10;
            let n_fields = 10;
            let converted_size =
                rec_get_converted_extra_size(data_size, n_fields, n_ext);

            assert_eq!(converted_size, 26);
        }
        // data size exceeding 1byte offset format
        {
            let data_size = REC_1BYTE_OFFS_LIMIT + 1;
            let n_ext = 0;
            let n_fields = 10;
            let converted_size =
                rec_get_converted_extra_size(data_size, n_fields, n_ext);

            assert_eq!(converted_size, 26);
        }

        // data size exceeding 1byte offset format and multiple external fields
        {
            let data_size = REC_1BYTE_OFFS_LIMIT + 1;
            let n_ext = 10;
            let n_fields = 10;
            let converted_size =
                rec_get_converted_extra_size(data_size, n_fields, n_ext);

            assert_eq!(converted_size, 26);
        }
    }

    #[test]
    fn test_rec_field_external_no_field_external() {
        let owning_page = create_records(
            10,
            vec![FieldType::String(Some("Hello World 2".to_string()))],
        );
        for_each_rec(&owning_page, |rec| {
            for i in 0..rec.rec_get_n_fields() {
                assert!(!rec.rec_nth_external(i));
            }
        });
    }

    #[ignore = "wrong premise: 127/1246-byte columns are only stored \
                externally once the btr layer converts an oversized record \
                to a big_rec (dtuple_convert_big_rec), which create_records \
                does not do; see test_rec_nth_external_flag for the flag"]
    #[test]
    fn test_rec_field_external_many_fields_external() {
        let owning_page = create_records(
            10,
            vec![
                FieldType::String(Some("Hello World 2".to_string())),
                FieldType::String(Some(random_string_with_seed(127, 42))),
                FieldType::String(Some(random_string_with_seed(1246, 42))),
            ],
        );
        for_each_rec(&owning_page, |rec| {
            assert!(!rec.rec_get_1byte_offs_flag());
            for i in 0..rec.rec_get_n_fields() {
                assert_eq!(rec.rec_nth_external(i), i != 0);
            }
        });
    }

    #[test]
    fn test_rec_needs_external() {
        assert_eq!(page_rec_needs_ext(100), false);
        assert_eq!(page_rec_needs_ext(100000), true);
    }

    #[test]
    fn test_record_field_data_is_sql_null() {
        let sql_null_data = RecordFieldData::SqlNullData();
        let string_data = RecordFieldData::Data("test".to_string());

        assert!(sql_null_data.is_sql_null());
        assert!(!string_data.is_sql_null());
    }

    #[test]
    fn test_record_field_data_or_panic() {
        let string_data = RecordFieldData::Data("test".to_string());
        assert_eq!(string_data.data_or_panic(), "test");

        // We can't test the panic case directly as it would crash the test
    }

    #[test]
    fn test_orphan_record_new_and_get_record() {
        let n_fields = 5;
        let mut orphan_record = OrphanRecord::new(vec![0; 100], n_fields);
        assert_eq!(orphan_record.origin(), REC_N_EXTRA_BYTES + 2 * n_fields);

        // A zeroed header has no fields, so it does not validate.
        assert!(matches!(orphan_record.record(), Err(DbErr::Corruption)));
        assert_eq!(orphan_record.record_mut().unwrap().rec_get_n_fields(), 0);
    }

    #[test]
    fn test_record_new_and_get_origin() {
        let mut buf = new_rec_buf();
        let rec = rec_mut(&mut buf);
        assert_eq!(rec.origin(), TEST_ORIGIN);
    }

    #[test]
    fn test_rec_get_prev() {
        let owning_page = create_records(
            3,
            vec![FieldType::String(Some("Test".to_string()))],
        );
        owning_page.with_page(|page| {
            let first = page.page_get_user_records()?[0];
            let second = page.next_some(first)?;
            assert_eq!(page.prev(second)?, Some(first));
            Ok(())
        });
    }

    #[test]
    fn test_rec_get_data_size() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello".to_string())),
                FieldType::String(Some("World".to_string())),
            ],
        );
        with_first_rec(&owning_page, |rec| {
            // The data size should be the sum of the field lengths
            // "Hello" (5) + "World" (5) = 10
            assert_eq!(rec.rec_get_data_size(), 10);
        });
    }

    #[test]
    fn test_rec_get_extra_size() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello".to_string())),
                FieldType::String(Some("World".to_string())),
            ],
        );
        with_first_rec(&owning_page, |rec| {
            // For 2 fields with 1-byte offsets, the extra size should be:
            // REC_N_EXTRA_BYTES (6) + n_fields (2) = 8
            assert_eq!(rec.rec_get_extra_size(), 8);
        });
    }

    #[test]
    fn test_rec_get_nth_field() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello".to_string())),
                FieldType::String(Some("World".to_string())),
            ],
        );
        with_first_rec(&owning_page, |rec| {
            // Get the first field
            let (offset, size) = rec.rec_get_nth_field(0);
            assert_eq!(size, 5); // "Hello" has 5 bytes

            // Get the second field
            let (offset, size) = rec.rec_get_nth_field(1);
            assert_eq!(size, 5); // "World" has 5 bytes
        });
    }

    #[test]
    fn test_rec_get_data() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello".to_string())),
                FieldType::String(Some("World".to_string())),
            ],
        );
        with_first_rec(&owning_page, |rec| {
            // Get the first field data
            let data = rec.rec_get_data(0).unwrap();
            match data {
                RecordFieldData::Data(s) => assert_eq!(s, "Hello"),
                RecordFieldData::SqlNullData() => {
                    panic!("Expected string data, got SQL NULL")
                }
            }

            // Get the second field data
            let data = rec.rec_get_data(1).unwrap();
            match data {
                RecordFieldData::Data(s) => assert_eq!(s, "World"),
                RecordFieldData::SqlNullData() => {
                    panic!("Expected string data, got SQL NULL")
                }
            }
        });
    }

    #[test]
    fn test_rec_get_nth_field_size() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello".to_string())),
                FieldType::String(Some("World".to_string())),
            ],
        );
        with_first_rec(&owning_page, |rec| {
            // Get the size of the first field
            let size = rec.rec_get_nth_field_size(0);
            assert_eq!(size, 5); // "Hello" has 5 bytes

            // Get the size of the second field
            let size = rec.rec_get_nth_field_size(1);
            assert_eq!(size, 5); // "World" has 5 bytes
        });
    }

    #[test]
    fn test_rec_validate() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello".to_string())),
                FieldType::String(Some("World".to_string())),
            ],
        );
        with_first_rec(&owning_page, |rec| {
            // The record should be valid
            assert!(rec.rec_validate());
        });
    }

    #[test]
    fn test_get_nth_field_byte_at_offset() {
        let owning_page = create_records(
            1,
            vec![FieldType::String(Some("Hello".to_string()))],
        );
        with_first_rec(&owning_page, |rec| {
            // Get the first byte of the first field
            let byte = rec.get_nth_field_byte_at_offset(0, 0);
            assert_eq!(byte, b'H');

            // Get the second byte of the first field
            let byte = rec.get_nth_field_byte_at_offset(0, 1);
            assert_eq!(byte, b'e');
        });
    }

    #[test]
    fn test_rec_set_bit_field_1_and_get_bit_field_1() {
        let mut buf = new_rec_buf();
        let mut rec = rec_mut(&mut buf);

        // Set a bit field
        rec.rec_set_bit_field_1(3, 1, 0x0F, 0);

        // Get the bit field
        let val = rec.rec_get_bit_field_1(1, 0x0F, 0);
        assert_eq!(val, 3);
    }

    #[test]
    fn test_rec_set_bit_field_2_and_get_bit_field_2() {
        let mut buf = new_rec_buf();
        let mut rec = rec_mut(&mut buf);

        // Set a bit field
        rec.rec_set_bit_field_2(300, 1, 0x0FFF, 0);

        // Get the bit field
        let val = rec.rec_get_bit_field_2(1, 0x0FFF, 0);
        assert_eq!(val, 300);
    }

    #[test]
    fn test_rec_get_field_start_offs() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello".to_string())),
                FieldType::String(Some("World".to_string())),
            ],
        );
        with_first_rec(&owning_page, |rec| {
            // The first field starts at offset 0
            assert_eq!(rec.rec_get_field_start_offs(0), 0);

            // The second field starts after the first field
            assert_eq!(rec.rec_get_field_start_offs(1), 5); // After "Hello"
        });
    }

    #[test]
    fn test_rec_get_nth_field_offs() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello".to_string())),
                FieldType::String(Some("World".to_string())),
            ],
        );
        with_first_rec(&owning_page, |rec| {
            // Get the offset and size of the first field
            let (offset, size) = rec.rec_get_nth_field_offs(0);
            assert_eq!(offset, 0);
            assert_eq!(size, 5); // "Hello" has 5 bytes

            // Get the offset and size of the second field
            let (offset, size) = rec.rec_get_nth_field_offs(1);
            assert_eq!(offset, 5); // After "Hello"
            assert_eq!(size, 5); // "World" has 5 bytes
        });
    }

    #[test]
    fn test_rec_set_1byte_offs_flag_custom() {
        let mut buf = new_rec_buf();
        let mut rec = rec_mut(&mut buf);

        // Set the 1-byte offset flag to true
        rec.rec_set_1byte_offs_flag(true);
        assert!(rec.rec_get_1byte_offs_flag());

        // Set the 1-byte offset flag to false
        rec.rec_set_1byte_offs_flag(false);
        assert!(!rec.rec_get_1byte_offs_flag());
    }

    #[test]
    fn test_record_new_checked_rejects_corruption() {
        let owning_page = create_records(
            1,
            vec![FieldType::String(Some("Test".to_string()))],
        );
        let (bytes, origin) = owning_page.with_page(|p| {
            Ok((p.as_bytes().to_vec(), p.page_get_user_records()?[0]))
        });
        assert!(Record::new_checked(&bytes[..], origin).is_ok());

        // An origin past the end of the buffer.
        assert!(matches!(
            Record::new_checked(&bytes[..], bytes.len() + 1),
            Err(DbErr::Corruption)
        ));

        // A field end pointing past the end of the buffer.
        let mut bad = bytes.clone();
        Record::at(&mut bad[..], origin)
            .unwrap()
            .rec_1_set_field_end_info(0, 0x7F);
        let short = &bad[..origin + 4];
        assert!(matches!(
            Record::new_checked(short, origin),
            Err(DbErr::Corruption)
        ));

        // Zero fields.
        let mut bad = bytes.clone();
        Record::at(&mut bad[..], origin).unwrap().rec_set_n_fields(0);
        assert!(matches!(
            Record::new_checked(&bad[..], origin),
            Err(DbErr::Corruption)
        ));
    }

    #[test]
    fn test_rec_to_string() {
        {
            let owning_page = create_records(
                1,
                vec![
                    FieldType::String(Some("Hello World".to_string())),
                    FieldType::String(Some("Mario".to_string())),
                    FieldType::String(Some("Mushroom".to_string())),
                ],
            );
            with_first_rec(&owning_page, |rec| {
                assert_eq!(
                    format!("{}", rec),
                    "PHYSICAL RECORD: n_fields 3; 1-byte offsets; info bits 0; n owned 0; fields  0:  Hello World; len: 11  1:  Mario; len: 5  2:  Mushroom; len: 8 "
                );
            });
        }

        {
            let owning_page = create_records(
                1,
                vec![
                    FieldType::String(Some("Hello World".to_string())),
                    FieldType::UnsignedInt(Some(19989)),
                    // FieldType::Double(Some(234.29)),
                ],
            );
            with_first_rec(&owning_page, |rec| {
                assert_eq!(
                    format!("{}", rec),
                    "PHYSICAL RECORD: n_fields 2; 1-byte offsets; info bits 0; n owned 0; fields  0:  Hello World; len: 11  1:  \u{15}N\0\0\0\0\0\0; len: 8 "
                );
            });
        }
    }

    #[test]
    fn test_rec_set_1byte_offs_flag() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello World".to_string())),
                FieldType::String(Some("Mario".to_string())),
                FieldType::String(Some("Mushroom".to_string())),
            ],
        );

        assert_eq!(
            with_first_rec(&owning_page, |r| r.rec_get_1byte_offs_flag()),
            true
        );
    }

    #[test]
    fn test_rec_set_2byte_offs_flag() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello World".to_string())),
                FieldType::String(Some("Mario".to_string())),
                FieldType::String(Some("Mushroom".to_string())),
                FieldType::String(Some("Donut".to_string())),
                FieldType::String(Some("Star Wars".to_string())),
                FieldType::String(Some(random_string_with_seed(127, 42))),
            ],
        );

        assert_eq!(
            with_first_rec(&owning_page, |r| r.rec_get_1byte_offs_flag()),
            false
        );
    }

    #[test]
    fn test_rec_offs_size_with_1byte_flag() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello World".to_string())),
                FieldType::String(Some("Mario".to_string())),
                FieldType::String(Some("Mushroom".to_string())),
                FieldType::String(Some("Donut".to_string())),
                FieldType::String(Some("Star Wars".to_string())),
            ],
        );

        with_first_rec(&owning_page, |rec| {
            assert_eq!(rec.rec_get_1byte_offs_flag(), true);
            // REC_N_EXTRA_BYTES = 6
            // Content of the record: Sum all bytes: 38
            // Field metadata = 5 * 1
            // Total = 6 + 38 + 5 = 49
            assert_eq!(rec.rec_offs_size(), 49);
        });
    }

    #[test]
    fn test_rec_offs_size_with_2byte_flag() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello World".to_string())),
                FieldType::String(Some("Mario".to_string())),
                FieldType::String(Some("Mushroom".to_string())),
                FieldType::String(Some("Donut".to_string())),
                FieldType::String(Some("Star Wars".to_string())),
                FieldType::String(Some(random_string_with_seed(127, 42))),
            ],
        );

        with_first_rec(&owning_page, |rec| {
            assert_eq!(rec.rec_get_1byte_offs_flag(), false);
            // REC_N_EXTRA_BYTES = 6
            // Content of the record: Sum all bytes: 38 + 127 = 165
            // Field metadata = 6 * 2
            // Total = 6 + 165 + 12 = 183
            assert_eq!(rec.rec_offs_size(), 183);
        });
    }

    #[test]
    fn test_rec_delete_mark() {
        let owning_page = create_records(
            1,
            vec![
                FieldType::String(Some("Hello World".to_string())),
                FieldType::String(Some("Mario".to_string())),
                FieldType::String(Some("Mushroom".to_string())),
            ],
        );

        owning_page.with_page_mut(|page| {
            let first = page.page_get_user_records()?[0];
            let mut rec = page.rec_mut(first)?;

            assert_eq!(rec.rec_get_deleted_flag(), false);
            rec.rec_set_deleted_flag(true);
            assert_eq!(rec.rec_get_deleted_flag(), true);
            rec.rec_set_deleted_flag(false);
            assert_eq!(rec.rec_get_deleted_flag(), false);
            Ok(())
        });
    }

    /// Regression: rec_nth_external used to compare
    /// `offs & REC_OFFS_EXTERNAL_MASK == REC_OFFS_EXTERNAL`, which can never
    /// be true, and the extern bit was neither written nor masked out.
    #[test]
    fn test_rec_nth_external_flag() {
        let mut dtuple = create_dtuples(
            1,
            vec![
                FieldType::String(Some("abc".to_string())),
                FieldType::String(Some("hello world".to_string())),
            ],
        )
        .remove(0);
        dtuple.fields[1].ext = true;

        let index = Index::new(PageId::dummy());
        let orphan = OrphanRecord::from_dtuple(&index, &dtuple, 1).unwrap();
        let rec = orphan.record().unwrap();

        // n_ext > 0 forces the 2-byte offsets format.
        assert!(!rec.rec_get_1byte_offs_flag());
        assert!(!rec.rec_nth_external(0));
        assert!(rec.rec_nth_external(1));

        // The extern flag must not leak into offsets/lengths.
        assert_eq!(rec.rec_get_nth_field_offs(0), (0, 3));
        assert_eq!(rec.rec_get_nth_field_offs(1), (3, 11));
        assert_eq!(rec.rec_get_data_size(), 14);
        assert_eq!(rec.rec_offs_size(), REC_N_EXTRA_BYTES + 2 * 2 + 14);
    }

    /// Regression: OrphanRecord reserved only `n_fields` bytes for the field
    /// offsets, so 2-byte-format records wrote before the start of the Vec.
    #[test]
    fn test_orphan_record_reserves_2byte_offsets() {
        let n_fields = 3;
        let orphan = OrphanRecord::new(vec![0u8; 64], n_fields);
        assert!(orphan.origin() >= REC_N_EXTRA_BYTES + 2 * n_fields);
    }

    /// Golden bytes: the 2-byte field-end entries are big-endian and lie
    /// before the 6-byte header, field 0 nearest to it.
    #[test]
    fn test_rec_2byte_field_end_is_big_endian() {
        let mut dtuple = create_dtuples(
            1,
            vec![
                FieldType::String(Some("abc".to_string())),
                FieldType::String(Some(random_string_with_seed(300, 7))),
            ],
        )
        .remove(0);
        dtuple.fields[1].ext = false;

        let index = Index::new(PageId::dummy());
        let orphan = OrphanRecord::from_dtuple(&index, &dtuple, 0).unwrap();
        let rec = orphan.record().unwrap();
        assert!(!rec.rec_get_1byte_offs_flag());

        let o = orphan.origin();
        let buf = rec.buf();
        // Field 0 ends at 3, field 1 at 303 = 0x012F.
        let f0 = o - REC_N_EXTRA_BYTES - 2;
        let f1 = o - REC_N_EXTRA_BYTES - 4;
        assert_eq!(&buf[f0..f0 + 2], &[0x00, 0x03]);
        assert_eq!(&buf[f1..f1 + 2], &[0x01, 0x2F]);
        assert_eq!(rec.rec_get_nth_field_offs(1), (3, 300));
    }

    /// ON_DISK.md section 10 row 28: a record with exactly
    /// REC_1BYTE_OFFS_LIMIT data bytes uses 1-byte offsets, matching the
    /// size rec_get_converted_extra_size reserves for it.
    #[test]
    fn test_rec_1byte_offs_limit_is_inclusive() {
        let index = Index::new(PageId::dummy());
        for (len, one_byte) in
            [(REC_1BYTE_OFFS_LIMIT, true), (REC_1BYTE_OFFS_LIMIT + 1, false)]
        {
            let dtuple = create_dtuples(
                1,
                vec![FieldType::String(Some(random_string_with_seed(len, 3)))],
            )
            .remove(0);
            let orphan =
                OrphanRecord::from_dtuple(&index, &dtuple, 0).unwrap();
            let rec = orphan.record().unwrap();
            assert_eq!(rec.rec_get_1byte_offs_flag(), one_byte, "len {len}");
            assert_eq!(
                rec.rec_get_extra_size(),
                rec_get_converted_extra_size(len, 1, 0)
            );
        }
    }

    /// ON_DISK.md section 10 row 27: status bits in the tuple's info bits
    /// do not leak into n_owned.
    #[test]
    fn test_rec_convert_masks_status_bits() {
        let mut dtuple = create_dtuples(
            1,
            vec![FieldType::String(Some("abc".to_string()))],
        )
        .remove(0);
        dtuple
            .dtuple_set_info_bits(REC_STATUS_NODE_PTR | REC_INFO_DELETED_FLAG);

        let index = Index::new(PageId::dummy());
        let orphan = OrphanRecord::from_dtuple(&index, &dtuple, 0).unwrap();
        let rec = orphan.record().unwrap();
        assert_eq!(rec.rec_get_n_owned(), 0);
        assert_eq!(rec.rec_get_info_bits(), REC_INFO_DELETED_FLAG);
        // Golden byte: info bits high nibble, n_owned low nibble.
        assert_eq!(rec.buf()[orphan.origin() - REC_INFO_BITS], 0x20);
    }
}
