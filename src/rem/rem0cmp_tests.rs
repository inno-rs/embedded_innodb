#[cfg(test)]
mod tests {
    use rstest::rstest;

    use crate::{
        data::data0types::{
            DATA_BINARY, DATA_BINARY_TYPE, DATA_BLOB, DATA_DECIMAL,
            DATA_DOUBLE, DATA_FLOAT, DATA_INT, DATA_VARCHAR, DTuple,
        },
        rem::{
            rem0cmp::*,
            rem0rec::{
                REC_INFO_MIN_REC_FLAG, rec_convert_dtuple_to_owned,
                rec_get_offsets, rec_set_info_bits,
            },
            rem0types::IndexDef,
        },
        tests::test0utils::{kv_index, kv_tuple},
    };

    fn d(
        mtype: usize,
        prtype: usize,
        a: Option<&[u8]>,
        b: Option<&[u8]>,
    ) -> i32 {
        cmp_data_data(default_client_cmp, mtype as u16, prtype as u32, a, b)
    }

    /// Byte strings of the padded types compare as if the shorter one
    /// were padded with spaces (`dtype_get_pad_char`); binary types do
    /// not pad.
    #[rstest]
    #[case(b"", b"", 0)]
    #[case(b"", b"a", -1)]
    #[case(b"a", b"b", -1)]
    #[case(b"abc", b"abd", -1)]
    #[case(b"abc", b"abcd", -1)]
    #[case(b"abc", b"ABC", 1)]
    #[case(b"abc", b"abc ", 0)]
    #[case(b"abc", b"abc\n", 1)]
    #[case(b"abc", b"abc!", -1)]
    #[case(b"Z", b"a", -1)]
    fn varchar_pads_with_spaces(
        #[case] a: &[u8],
        #[case] b: &[u8],
        #[case] want: i32,
    ) {
        assert_eq!(d(DATA_VARCHAR, 0, Some(a), Some(b)), want);
        assert_eq!(d(DATA_VARCHAR, 0, Some(b), Some(a)), -want);
    }

    #[test]
    fn binary_does_not_pad() {
        // DATA_BINARY with the binary charset: no pad character, the
        // longer field is greater.
        let bin = DATA_BINARY_TYPE | (63 << 16);
        assert_eq!(d(DATA_BINARY, bin, Some(b"abc"), Some(b"abc ")), -1);
        assert_eq!(
            d(DATA_INT, 0, Some(&[0, 0, 0, 1]), Some(&[0, 0, 1, 0])),
            -1
        );
        assert_eq!(
            d(DATA_BLOB, DATA_BINARY_TYPE, Some(b"ab"), Some(b"ab\0")),
            -1
        );
    }

    #[test]
    fn nulls_are_smallest() {
        assert_eq!(d(DATA_VARCHAR, 0, None, None), 0);
        assert_eq!(d(DATA_VARCHAR, 0, None, Some(b"")), -1);
        assert_eq!(d(DATA_VARCHAR, 0, Some(b""), None), 1);
    }

    #[test]
    fn floats_and_doubles_are_little_endian_numbers() {
        let f = |x: f32| x.to_le_bytes();
        assert_eq!(d(DATA_FLOAT, 0, Some(&f(1.0e30)), Some(&f(1.0e30))), 0);
        assert_eq!(d(DATA_FLOAT, 0, Some(&f(-3.4e38)), Some(&f(-3.0e38))), -1);
        assert_eq!(d(DATA_FLOAT, 0, Some(&f(0.0)), Some(&f(-1.0e-38))), 1);
        let g = |x: f64| x.to_le_bytes();
        assert_eq!(d(DATA_DOUBLE, 0, Some(&g(2.5)), Some(&g(-7.0))), 1);
        assert_eq!(d(DATA_DOUBLE, 0, Some(&g(1e300)), Some(&g(1e301))), -1);
    }

    #[rstest]
    #[case(b"1", b"2", -1)]
    #[case(b"10", b"9", 1)]
    #[case(b"-10", b"-9", -1)]
    #[case(b"-1", b"1", -1)]
    #[case(b"  +007", b"7", 0)]
    #[case(b"123.45", b"123.46", -1)]
    fn decimals_compare_as_ascii_numbers(
        #[case] a: &[u8],
        #[case] b: &[u8],
        #[case] want: i32,
    ) {
        assert_eq!(d(DATA_DECIMAL, 0, Some(a), Some(b)), want);
    }

    fn rec(index: &IndexDef, t: &DTuple) -> (Vec<u8>, usize) {
        rec_convert_dtuple_to_owned(index, t, 0).unwrap()
    }

    #[rstest]
    fn dtuple_rec_with_match(#[values(false, true)] comp: bool) {
        let index = kv_index(comp);
        let (b, r) =
            rec(&index, &kv_tuple(&index, 0x0102_0304, Some(b"hello")));
        let offsets = rec_get_offsets(&b, r, &index, usize::MAX).unwrap();
        let run = |t: &DTuple| {
            let (mut f, mut by) = (0, 0);
            let c = cmp_dtuple_rec_with_match(
                index.cmp, t, &b, r, &offsets, &mut f, &mut by,
            );
            (c, f, by)
        };
        assert_eq!(
            run(&kv_tuple(&index, 0x0102_0304, Some(b"hello"))),
            (0, 2, 0)
        );
        assert_eq!(
            run(&kv_tuple(&index, 0x0102_0304, Some(b"help"))),
            (1, 1, 3)
        );
        assert_eq!(
            run(&kv_tuple(&index, 0x0102_0300, Some(b"hello"))),
            (-1, 0, 3)
        );
        assert_eq!(run(&kv_tuple(&index, 0x0102_0304, None)), (-1, 1, 0));
        // Only n_fields_cmp fields are compared.
        let mut t = kv_tuple(&index, 0x0102_0304, Some(b"zzz"));
        t.n_fields_cmp = 1;
        assert_eq!(run(&t), (0, 1, 0));
        // The MIN_REC flag on the tuple makes it smaller than any record.
        t.info_bits = REC_INFO_MIN_REC_FLAG as usize;
        assert_eq!(run(&t).0, -1);
        // A record with the flag is smaller than any tuple without it.
        let mut b2 = b.clone();
        rec_set_info_bits(&mut b2, r, comp, REC_INFO_MIN_REC_FLAG);
        let (mut f, mut by) = (0, 0);
        let t = kv_tuple(&index, 0, None);
        assert_eq!(
            cmp_dtuple_rec_with_match(
                index.cmp, &t, &b2, r, &offsets, &mut f, &mut by
            ),
            1
        );
    }

    #[rstest]
    fn rec_rec(#[values(false, true)] comp: bool) {
        let index = kv_index(comp);
        type Case<'a> = (u32, Option<&'a [u8]>, u32, Option<&'a [u8]>, i32);
        let cases: &[Case] = &[
            (1, Some(b"a"), 1, Some(b"a"), 0),
            (1, Some(b"a"), 2, Some(b"a"), -1),
            (2, None, 1, Some(b"z"), 1),
            (1, None, 1, Some(b""), -1),
            (1, Some(b"ab"), 1, Some(b"ab  "), 0),
            (1, Some(b"abc"), 1, Some(b"abd"), -1),
        ];
        for &(k1, v1, k2, v2, want) in cases {
            let (b1, r1) = rec(&index, &kv_tuple(&index, k1, v1));
            let (b2, r2) = rec(&index, &kv_tuple(&index, k2, v2));
            let o1 = rec_get_offsets(&b1, r1, &index, usize::MAX).unwrap();
            let o2 = rec_get_offsets(&b2, r2, &index, usize::MAX).unwrap();
            assert_eq!(
                cmp_rec_rec(&b1, r1, &o1, &b2, r2, &o2, &index),
                want,
                "{k1} {v1:?} {k2} {v2:?}"
            );
            assert_eq!(cmp_rec_rec(&b2, r2, &o2, &b1, r1, &o1, &index), -want);
        }
    }

    #[test]
    fn prefix_of_rec() {
        let index = kv_index(true);
        let (b, r) =
            rec(&index, &kv_tuple(&index, 5, Some(b"prefix-and-more")));
        let offsets = rec_get_offsets(&b, r, &index, usize::MAX).unwrap();
        assert!(cmp_dtuple_is_prefix_of_rec(
            index.cmp,
            &kv_tuple(&index, 5, Some(b"prefix")),
            &b,
            r,
            &offsets
        ));
        assert!(!cmp_dtuple_is_prefix_of_rec(
            index.cmp,
            &kv_tuple(&index, 5, Some(b"prefiz")),
            &b,
            r,
            &offsets
        ));
        assert!(!cmp_dtuple_is_prefix_of_rec(
            index.cmp,
            &kv_tuple(&index, 6, Some(b"p")),
            &b,
            r,
            &offsets
        ));
    }
}
