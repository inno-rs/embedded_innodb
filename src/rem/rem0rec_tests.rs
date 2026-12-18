#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use crate::{
        data::data0types::{
            DATA_NOT_NULL, DATA_SYS_CHILD, DFieldBuilder, DTuple, DType,
        },
        innodb::innodb0types::UNIV_SQL_NULL,
        rem::{rem0rec::*, rem0types::IndexDef},
        tests::test0utils::{kv_index, kv_tuple},
    };

    fn convert(index: &IndexDef, t: &DTuple) -> (Vec<u8>, usize) {
        rec_convert_dtuple_to_owned(index, t, 0).unwrap()
    }

    fn node_ptr(index: &IndexDef, key: u32, child: u32) -> DTuple {
        let mut t = kv_tuple(index, key, None);
        t.n_fields = 2;
        t.n_fields_cmp = 1;
        t.fields[1] = DFieldBuilder::default()
            .data(child.to_be_bytes().to_vec())
            .len(4)
            .dtype(DType {
                m_type: DATA_SYS_CHILD as u16,
                pr_type: DATA_NOT_NULL,
                len: 4,
                mb_min_len: 0,
                mb_max_len: 0,
            })
            .build()
            .unwrap();
        t.info_bits = REC_STATUS_NODE_PTR as usize;
        t
    }

    /// REDUNDANT records, byte for byte as 1.0.6 builds them.
    #[test]
    fn redundant_golden_bytes() {
        let index = kv_index(false);
        let (b, rec) = convert(&index, &kv_tuple(&index, 1, Some(b"ab")));
        assert_eq!(rec, 8);
        assert_eq!(
            b,
            [
                0x06, 0x04, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0, 0, 0, 1,
                b'a', b'b'
            ]
        );
        assert!(rec_get_1byte_offs_flag(&b, rec));
        assert_eq!(rec_get_n_fields_old(&b, rec), 2);

        // SQL NULL VARCHAR: no data, the NULL bit in the end offset.
        let (b, rec) = convert(&index, &kv_tuple(&index, 1, None));
        assert_eq!(
            b,
            [0x84, 0x04, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0, 0, 0, 1]
        );
        let offsets = rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
        assert!(offsets.nth_sql_null(1));
        assert_eq!(rec_get_nth_field(&b, rec, &offsets, 1), None);

        // More than 127 data bytes: 2-byte offsets, short flag clear.
        let val = vec![b'x'; 200];
        let (b, rec) = convert(&index, &kv_tuple(&index, 2, Some(&val)));
        assert_eq!(rec, 10);
        assert_eq!(
            &b[..10],
            &[0x00, 0xCC, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00]
        );
        assert!(!rec_get_1byte_offs_flag(&b, rec));
        let offsets = rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
        assert_eq!(rec_get_nth_field(&b, rec, &offsets, 1), Some(&val[..]));
        assert_eq!(offsets.size(), 10 + 204);
    }

    /// COMPACT records, byte for byte as 1.0.6 builds them.
    #[test]
    fn compact_golden_bytes() {
        let index = kv_index(true);
        let (b, rec) = convert(&index, &kv_tuple(&index, 1, Some(b"ab")));
        // lengths, null bitmap, info/n_owned, heap_no/status, next.
        assert_eq!(
            b,
            [0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0, 0, 0, 1, b'a', b'b']
        );
        assert_eq!(rec, 7);

        let (b, rec) = convert(&index, &kv_tuple(&index, 1, None));
        assert_eq!(b, [0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0, 0, 0, 1]);
        assert_eq!(rec, 6);

        // VARCHAR(400) of 300 bytes: a 2-byte length, high byte first in
        // the (downward growing) lengths area.
        let val = vec![b'y'; 300];
        let (b, rec) = convert(&index, &kv_tuple(&index, 3, Some(&val)));
        assert_eq!(
            &b[..rec],
            &[0x2C, 0x81, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]
        );
        let offsets = rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
        assert_eq!(rec_get_nth_field(&b, rec, &offsets, 1), Some(&val[..]));
        // ... but 100 bytes fit a 1-byte length.
        let (b, rec) =
            convert(&index, &kv_tuple(&index, 3, Some(&[b'z'; 100])));
        assert_eq!(&b[..rec], &[100, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);

        // Node pointer: status 1, the child page number last, no null
        // bitmap entry for the child.
        let (b, rec) = convert(&index, &node_ptr(&index, 9, 77));
        assert_eq!(
            b,
            [0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 9, 0, 0, 0, 77]
        );
        assert_eq!(rec_get_status(&b, rec), REC_STATUS_NODE_PTR);
        assert!(rec_get_node_ptr_flag(&b, rec));
        let offsets = rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
        assert_eq!(offsets.n_fields(), 2);
        assert_eq!(
            rec_get_nth_field(&b, rec, &offsets, 1),
            Some(&77u32.to_be_bytes()[..])
        );
    }

    #[rstest]
    fn header_fields(#[values(false, true)] comp: bool) {
        let index = kv_index(comp);
        let (mut b, rec) =
            convert(&index, &kv_tuple(&index, 5, Some(b"hello")));
        rec_set_heap_no(&mut b, rec, comp, 8191);
        rec_set_n_owned(&mut b, rec, comp, 8);
        rec_set_next_offs(&mut b, rec, comp, 0);
        rec_set_deleted_flag(&mut b, rec, comp, true);
        assert_eq!(rec_get_heap_no(&b, rec, comp), 8191);
        assert_eq!(rec_get_n_owned(&b, rec, comp), 8);
        assert!(rec_get_deleted_flag(&b, rec, comp));
        rec_set_deleted_flag(&mut b, rec, comp, false);
        assert!(!rec_get_deleted_flag(&b, rec, comp));
        assert_eq!(rec_get_heap_no(&b, rec, comp), 8191);
        assert_eq!(rec_get_n_owned(&b, rec, comp), 8);
        if !comp {
            assert_eq!(rec_get_n_fields_old(&b, rec), 2);
            assert!(rec_get_1byte_offs_flag(&b, rec));
        }
        let offsets = rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
        assert!(rec_validate(&b, rec, &offsets));
    }

    #[rstest]
    fn copy_prefix(#[values(false, true)] comp: bool) {
        let index = kv_index(comp);
        let (b, rec) =
            convert(&index, &kv_tuple(&index, 0xABCD, Some(b"value")));
        let t = rec_copy_prefix_to_dtuple(&b, rec, &index, 1).unwrap();
        assert_eq!(t.n_fields, 1);
        assert_eq!(t.fields[0].data, 0xABCDu32.to_be_bytes());
        let t = rec_copy_prefix_to_dtuple(&b, rec, &index, 2).unwrap();
        assert_eq!(t.fields[1].data, b"value");

        let (buf, origin) =
            rec_copy_prefix_to_buf(&b, rec, &index, 1).unwrap();
        let offsets = rec_get_offsets(&buf, origin, &index, 1).unwrap();
        assert_eq!(
            rec_get_nth_field(&buf, origin, &offsets, 0),
            Some(&0xABCDu32.to_be_bytes()[..])
        );
        if !comp {
            assert_eq!(rec_get_n_fields_old(&buf, origin), 1);
        }
    }

    #[rstest]
    fn set_nth_field(#[values(false, true)] comp: bool) {
        let index = kv_index(comp);
        let (mut b, rec) = convert(&index, &kv_tuple(&index, 1, Some(b"abc")));
        let offsets = rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
        rec_set_nth_field(&mut b, rec, &offsets, 1, Some(b"xyz")).unwrap();
        rec_set_nth_field(&mut b, rec, &offsets, 0, Some(&7u32.to_be_bytes()))
            .unwrap();
        let offsets = rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
        assert_eq!(rec_get_nth_field(&b, rec, &offsets, 1), Some(&b"xyz"[..]));
        assert_eq!(
            rec_get_nth_field(&b, rec, &offsets, 0),
            Some(&7u32.to_be_bytes()[..])
        );
        if !comp {
            // REDUNDANT keeps the space of a field set to NULL.
            rec_set_nth_field(&mut b, rec, &offsets, 1, None).unwrap();
            let offsets =
                rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
            assert!(offsets.nth_sql_null(1));
            assert_eq!(offsets.nth_size(1), 3);
        }
    }

    #[rstest]
    fn extern_bit(#[values(false, true)] comp: bool) {
        let index = kv_index(comp);
        // A field long enough for 2-byte lengths (COMPACT) or offsets
        // (REDUNDANT).
        let val = vec![b'e'; 768 + BTR_EXTERN_FIELD_REF_SIZE];
        let (mut b, rec) = convert(&index, &kv_tuple(&index, 1, Some(&val)));
        let mut offsets =
            rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
        assert!(!offsets.any_extern());
        rec_set_nth_field_extern_bit(&mut b, rec, &index, &mut offsets, 1)
            .unwrap();
        let offsets2 = rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
        assert!(offsets2.nth_extern(1));
        assert!(!offsets2.nth_extern(0));
        assert_eq!(offsets2.n_extern(), 1);
        assert_eq!(offsets2.nth_size(1), val.len());
        assert_eq!(offsets.nth_extern(1), offsets2.nth_extern(1));
        if comp {
            // A COMPACT fixed-length key has no length bytes: no flag.
            assert!(
                rec_set_nth_field_extern_bit(
                    &mut b,
                    rec,
                    &index,
                    &mut offsets,
                    0
                )
                .is_err()
            );
        }
    }

    #[rstest]
    fn converted_size_matches(#[values(false, true)] comp: bool) {
        let index = kv_index(comp);
        for len in [
            None,
            Some(0),
            Some(1),
            Some(127),
            Some(128),
            Some(255),
            Some(256),
            Some(400),
        ] {
            let val = len.map(|l| vec![b'q'; l]);
            let t = kv_tuple(&index, 1, val.as_deref());
            let size = rec_get_converted_size(&index, &t, 0).unwrap();
            let (b, rec) = convert(&index, &t);
            let offsets =
                rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
            assert_eq!(offsets.size(), size, "{len:?}");
            assert_eq!(b.len(), size);
            assert_eq!(rec_get_start(rec, &offsets), 0);
            assert_eq!(rec_get_end(rec, &offsets), size);
            assert!(rec_validate(&b, rec, &offsets));
            let back = rec_copy_prefix_to_dtuple(&b, rec, &index, 2).unwrap();
            assert_eq!(back.fields[1].len, len.unwrap_or(UNIV_SQL_NULL));
        }
    }

    #[test]
    fn offsets_reject_garbage() {
        let index = kv_index(true);
        // Too short for the header.
        assert!(rec_get_offsets(&[0u8; 3], 2, &index, usize::MAX).is_err());
        let index = kv_index(false);
        // A REDUNDANT header claiming zero fields.
        let b = [0u8; 16];
        assert!(rec_get_offsets(&b, 8, &index, usize::MAX).is_err());
    }

    proptest! {
        /// Records round-trip through convert / offsets / copy_prefix in
        /// both formats.
        #[test]
        fn round_trip(comp in any::<bool>(), key in any::<u32>(), val in proptest::option::of(proptest::collection::vec(any::<u8>(), 0..400))) {
            let index = kv_index(comp);
            let t = kv_tuple(&index, key, val.as_deref());
            let (b, rec) = convert(&index, &t);
            let offsets = rec_get_offsets(&b, rec, &index, usize::MAX).unwrap();
            prop_assert!(rec_validate(&b, rec, &offsets));
            prop_assert_eq!(rec_get_nth_field(&b, rec, &offsets, 0), Some(&key.to_be_bytes()[..]));
            prop_assert_eq!(rec_get_nth_field(&b, rec, &offsets, 1), val.as_deref());
            let mut copy = vec![0u8; b.len() + 10];
            let r2 = rec_copy(&mut copy, 10, &b, rec, &offsets).unwrap();
            prop_assert_eq!(r2, rec + 10);
            prop_assert_eq!(&copy[10..], &b[..]);
        }
    }
}
