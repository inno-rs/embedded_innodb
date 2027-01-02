#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use crate::{
        data::data0types::{
            DATA_BINARY, DATA_BLOB, DATA_FIXBINARY, DATA_NOT_NULL,
            DATA_SYS_CHILD, DFieldBuilder, DTuple, DType,
        },
        innodb::innodb0types::UNIV_SQL_NULL,
        rem::{
            rem0rec::*,
            rem0types::{
                DICT_CLUSTERED, DICT_NORMALIZED, DICT_UNIQUE, FieldDef,
                IndexDef,
            },
        },
        tests::{
            test0rules::{Plant, plant},
            test0utils::{kv_index, kv_tuple},
        },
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

    /// A tuple that is filled again has nothing of the record before.
    #[rstest]
    fn a_prefix_is_copied_into_an_old_tuple(
        #[values(false, true)] comp: bool,
    ) {
        let index = kv_index(comp);
        let mut t = DTuple::new(2);
        let values =
            [Some(300), None, Some(3), Some(0), None, Some(40), Some(5)];
        for (key, len) in values.into_iter().enumerate() {
            let val = len.map(|l| vec![key as u8; l]);
            let row = kv_tuple(&index, key as u32, val.as_deref());
            let (b, rec) = convert(&index, &row);
            (t.info_bits, t.n_fields_cmp) = (key, 1);
            t.fields[1].ext = true;
            rec_copy_prefix_into(&b, rec, &index, &mut t).unwrap();
            let new = rec_copy_prefix_to_dtuple(&b, rec, &index, 2).unwrap();
            assert_eq!(format!("{t:?}"), format!("{new:?}"));
            assert_eq!(t.fields[1].data, val.unwrap_or_default());
            // Too short for the header.
            let r = rec_copy_prefix_into(&[0; 3], 2, &index, &mut t);
            assert!(r.is_err());
            assert_eq!(format!("{t:?}"), format!("{new:?}"));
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

    /// The child page number alone is the same as with all offsets, and so are
    /// the errors, whatever byte of the node pointer is damaged and wherever
    /// the page ends.
    #[rstest]
    fn child_of_a_node_pointer(#[values(0, 1, 6, 10)] left_out: usize) {
        let flags = DICT_CLUSTERED | DICT_UNIQUE;
        let normalized = flags | DICT_NORMALIZED;
        // A long key has a length of two bytes.
        for (flags, len) in [(flags, 6), (normalized, 6), (normalized, 200)] {
            if left_out > 0 && flags & DICT_NORMALIZED == 0 {
                continue;
            }
            let fields = vec![
                FieldDef::new(DATA_BINARY as u16, 0, 300, true),
                FieldDef::new(
                    DATA_BINARY as u16,
                    DATA_NOT_NULL as u32,
                    4,
                    false,
                ),
            ];
            let index = IndexDef::new(7, 0, 3, true, flags, 2, fields);
            let mut t = DTuple::new(3);
            let data = [&vec![b'k'; len][..], &[1, 2, 3, 4], &[0, 0, 0, 77]];
            for (i, data) in data.into_iter().enumerate() {
                t.fields[i] = DFieldBuilder::default()
                    .len(data.len())
                    .data(data.to_vec())
                    .dtype(index.fields[i.min(1)].dtype())
                    .build()
                    .unwrap();
            }
            t.info_bits = REC_STATUS_NODE_PTR as usize;
            let (whole, rec) = convert(&index, &t);
            let b = [&whole[..rec], &whole[rec + left_out..]].concat();
            let slow = |b: &[u8]| {
                let n = usize::MAX;
                let o = rec_get_offsets_left_out(b, rec, &index, n, left_out)?;
                let n = o.n_fields() - 1;
                let (at, len) = o.nth_on_page(n)?;
                assert_eq!(len, Some(REC_NODE_PTR_SIZE));
                Ok(b[rec + at..][..REC_NODE_PTR_SIZE].try_into().unwrap())
            };
            let same = |b: &[u8]| match rec_get_node_ptr_child(
                b, rec, &index, left_out,
            ) {
                Ok(None) => {
                    let status = rec_get_status(b, rec);
                    assert_ne!(status, REC_STATUS_NODE_PTR);
                }
                r => assert_eq!(r.map(Option::unwrap), slow(b)),
            };
            assert_eq!(slow(&b), Ok([0, 0, 0, 77]));
            same(&b);
            for end in rec..b.len() {
                same(&b[..end]);
            }
            for i in 0..b.len() {
                for x in 1..=u8::MAX {
                    let mut b = b.clone();
                    b[i] ^= x;
                    same(&b);
                }
            }
        }
    }

    /// A record is copied from each number of missing bytes to each other
    /// one: within the first field, all of it, within the second one, which
    /// has a fixed length, and the whole key.
    #[rstest]
    fn copy_left_out(#[values(false, true)] comp: bool) {
        let key = b"smith\0\x01\x02\x03\x04";
        let mut index = IndexDef::new(
            7,
            0,
            3,
            comp,
            DICT_NORMALIZED | DICT_CLUSTERED | DICT_UNIQUE,
            2,
            vec![
                FieldDef::encoded(0),
                FieldDef::encoded(4),
                FieldDef::new(DATA_BINARY as u16, 0, 300, true),
            ],
        );
        index.n_nullable = 1;
        let mut t = DTuple::new(3);
        for (i, data) in
            [&key[..6], &key[6..], &[0xEE; 200][..]].into_iter().enumerate()
        {
            t.fields[i] = DFieldBuilder::default()
                .len(data.len())
                .data(data.to_vec())
                .dtype(index.fields[i].dtype())
                .build()
                .unwrap();
        }
        let (whole, rec) = convert(&index, &t);
        let cut = |n: usize| [&whole[..rec], &whole[rec + n..]].concat();
        let offsets = |b: &[u8], n| {
            rec_get_offsets_left_out(b, rec, &index, usize::MAX, n).unwrap()
        };
        for from in 0..=key.len() {
            let offsets = offsets(&cut(from), from);
            assert_eq!(offsets.size(), cut(from).len());
            for to in 0..=key.len() {
                // Bytes around both records, which don't belong to them.
                let src = [&[0xAA; 3][..], &cut(from), &[0xBB; 20]].concat();
                let mut dst = vec![0xCC; whole.len() + 9];
                let new = rec_copy_left_out(
                    &mut dst,
                    4,
                    &src,
                    3 + rec,
                    &offsets,
                    &key[..from],
                    to,
                )
                .unwrap();
                assert_eq!(new, 4 + rec);
                let size = rec_size_left_out(&offsets, to).unwrap();
                let want =
                    [&[0xCC; 4][..], &cut(to), &vec![0xCC; to + 5]].concat();
                assert_eq!(dst, want, "{from} to {to}");
                assert_eq!(size, cut(to).len());
            }
        }
        // More than the record has, and a place that is too small.
        let offsets = offsets(&whole, 0);
        let n = offsets.data_size() + 1;
        assert!(rec_size_left_out(&offsets, n).is_err());
        let copy = |len: usize, to| {
            let mut dst = vec![0; len];
            rec_copy_left_out(&mut dst, 0, &whole, rec, &offsets, &[], to)
        };
        assert!(copy(whole.len(), n).is_err());
        assert!(copy(whole.len() - 3, 2).is_err());
        assert!(copy(whole.len() - 2, 2).is_ok());
    }

    /// Reads records with the fields `kinds`: with each number of fields, with
    /// SQL NULL in the fields that `nulls` has a bit for, with external fields
    /// and as node pointers. Each field must be the one that was written.
    fn check_ends(kinds: &[usize], nulls: u32, comp: bool) {
        let fields: Vec<_> = kinds
            .iter()
            .map(|kind| {
                let not_null = DATA_NOT_NULL as u32;
                let (mtype, prtype, len) = [
                    (DATA_FIXBINARY, 0, 4),
                    (DATA_FIXBINARY, not_null, 7),
                    (DATA_BINARY, 0, 200),
                    (DATA_BLOB, 0, 0),
                    (DATA_BINARY, not_null, 300),
                ][*kind];
                FieldDef::new(mtype as u16, prtype, len, comp)
            })
            .collect();
        let n = fields.len();
        // A secondary index: all of its fields are in the node pointers.
        let plain = IndexDef::new(7, 0, 3, comp, 0, n, fields);
        let mut index = plain.clone();
        index.note_fixed_lens();
        for (is_node_ptr, external) in
            [(false, false), (false, true), (true, false)]
        {
            let mut t = DTuple::new(n + usize::from(is_node_ptr));
            let mut n_ext = 0;
            for i in 0..n {
                let f = &plain.fields[i];
                let is_ext = external && f.mtype as usize == DATA_BLOB;
                let len = match f.fixed_len {
                    _ if is_ext => 20 + i,
                    0 if f.is_big() && i % 2 == 0 => 130 + i,
                    0 => 3 * i,
                    len => len as usize,
                };
                let is_null = f.nullable() && nulls >> i & 1 != 0;
                n_ext += usize::from(is_ext && !is_null);
                let data = vec![i as u8 + 1; if is_null { 0 } else { len }];
                t.fields[i] = DFieldBuilder::default()
                    .len(if is_null { UNIV_SQL_NULL } else { len })
                    .data(data)
                    .ext(is_ext && !is_null)
                    .dtype(f.dtype())
                    .build()
                    .unwrap();
            }
            if is_node_ptr {
                t.fields[n] =
                    node_ptr(&kv_index(true), 0, 77).fields.swap_remove(1);
                t.info_bits = REC_STATUS_NODE_PTR as usize;
            }
            let (b, rec) =
                rec_convert_dtuple_to_owned(&plain, &t, n_ext).unwrap();
            let case = format!("{kinds:?} {nulls:b} {is_node_ptr} {external}");
            for n_limit in (0..=t.n_fields).chain([usize::MAX]) {
                let get = |index| rec_get_offsets(&b, rec, index, n_limit);
                let offsets = get(&index);
                assert_eq!(offsets, get(&plain), "{case} {n_limit}");
                let Ok(offsets) = offsets else { continue };
                for i in 0..offsets.n_fields() {
                    let f = &t.fields[i];
                    let want = (!f.dfield_is_null()).then_some(&f.data[..]);
                    let got = rec_get_nth_field(&b, rec, &offsets, i);
                    assert_eq!(got, want, "{case} field {i}");
                    assert_eq!(offsets.nth_extern(i), f.ext, "{case} {i}");
                }
            }
            let sizes = |index| rec_get_sizes(&b, rec, index, 0).unwrap();
            let (new, old) = (sizes(&index), sizes(&plain));
            assert_eq!((new.size, new.extra), (old.size, old.extra), "{case}");
            assert_eq!(new.size, b.len(), "{case}");
        }
    }

    /// The ends of the fields are right wherever a field of variable length or
    /// SQL NULL is.
    #[rstest]
    fn ends_of_fields(#[values(false, true)] comp: bool) {
        for n in 1..=4 {
            for layout in 0..5usize.pow(n) {
                let kinds: Vec<_> =
                    (0..n).map(|i| layout / 5usize.pow(i) % 5).collect();
                for nulls in 0..1 << n {
                    check_ends(&kinds, nulls, comp);
                }
            }
        }
        // More than one byte of NULL bits.
        let kinds = [1, 0, 0, 2, 0, 0, 0, 3, 0, 0, 1, 0, 2, 0, 0, 0, 0, 0, 4];
        check_ends(&kinds, 0, comp);
        for i in 0..kinds.len() {
            check_ends(&kinds, 1 << i, comp);
            check_ends(&kinds, 1 << i | 1 << 11, comp);
        }
    }

    /// The test before notices a NULL that isn't seen.
    #[test]
    fn a_null_that_is_not_seen_is_found() {
        plant(Some(Plant::NullNotSeen));
        let found =
            std::panic::catch_unwind(|| check_ends(&[1, 0, 1], 2, true));
        plant(None);
        assert!(found.is_err());
    }

    /// The same for a record that lacks its first bytes, also if it is damaged.
    #[test]
    fn ends_of_fields_with_left_out_bytes() {
        let fields = vec![
            FieldDef::encoded(4),
            FieldDef::encoded(0),
            FieldDef::encoded(4),
            FieldDef::new(DATA_FIXBINARY as u16, 0, 6, true),
            FieldDef::new(DATA_BINARY as u16, 0, 300, true),
            FieldDef::new(DATA_FIXBINARY as u16, 0, 5, true),
        ];
        let flags = DICT_NORMALIZED | DICT_CLUSTERED | DICT_UNIQUE;
        let plain = IndexDef::new(7, 0, 3, true, flags, 3, fields);
        let mut index = plain.clone();
        index.note_fixed_lens();
        let data = [4, 5, 4, 6, 200, 5];
        for null in 3..7 {
            let mut t = DTuple::new(6);
            for (i, len) in data.into_iter().enumerate() {
                let is_null = i == null;
                t.fields[i] = DFieldBuilder::default()
                    .len(if is_null { UNIV_SQL_NULL } else { len })
                    .data(vec![i as u8; if is_null { 0 } else { len }])
                    .dtype(plain.fields[i].dtype())
                    .build()
                    .unwrap();
            }
            let (whole, rec) = convert(&plain, &t);
            for left_out in 0..=13 {
                let b = [&whole[..rec], &whole[rec + left_out..]].concat();
                let same = |b: &[u8]| {
                    let get = |index| {
                        let n = usize::MAX;
                        rec_get_offsets_left_out(b, rec, index, n, left_out)
                    };
                    assert_eq!(get(&index), get(&plain));
                    get(&index).is_ok()
                };
                assert!(same(&b));
                for i in 0..rec {
                    for x in 1..=u8::MAX {
                        let mut b = b.clone();
                        b[i] ^= x;
                        same(&b);
                    }
                }
            }
        }
    }
}
