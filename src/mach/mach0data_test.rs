#[cfg(test)]
mod tests {
    use crate::mach::mach0data::{
        mach_dulint_get_compressed_size, mach_dulint_get_much_compressed_size,
        mach_dulint_parse_compressed, mach_dulint_parse_much_compressed,
        mach_dulint_write_compressed, mach_dulint_write_much_compressed,
        mach_get_compressed_size, mach_parse_compressed, mach_read_from_1,
        mach_read_from_2, mach_read_from_3, mach_read_from_4,
        mach_read_from_8, mach_write_compressed, mach_write_to_1,
        mach_write_to_2, mach_write_to_3, mach_write_to_4, mach_write_to_8,
    };

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    // Golden vectors produced by compiling the 1.0.6 reference
    // `mach_write_compressed` (include/mach0data.ic) and printing its output.
    const COMPRESSED_GOLDEN: &[(u32, &str)] = &[
        (0, "00"),
        (1, "01"),
        (0x7F, "7f"),
        (0x80, "8080"),
        (0x3FFF, "bfff"),
        (0x4000, "c04000"),
        (0x1F_FFFF, "dfffff"),
        (0x20_0000, "e0200000"),
        (0x0FFF_FFFF, "efffffff"),
        (0x1000_0000, "f010000000"),
        (0x1234_5678, "f012345678"),
        (0xFF00_0000, "f0ff000000"),
        (0xFFFF_FC00, "f0fffffc00"),
        (0xFFFF_FFFE, "f0fffffffe"),
        (0xFFFF_FFFF, "f0ffffffff"),
    ];

    #[test]
    fn compressed_matches_reference_golden() {
        for &(v, want) in COMPRESSED_GOLDEN {
            let mut buf = [0u8; 5];
            let n = mach_write_compressed(&mut buf, v);
            assert_eq!(hex(&buf[..n]), want, "value {v:#x}");
            assert_eq!(n, mach_get_compressed_size(v));
            assert_eq!(mach_parse_compressed(&buf[..n]), Some((v, n)));
        }
    }

    #[test]
    fn compressed_parse_rejects_truncated_input() {
        for &(v, _) in COMPRESSED_GOLDEN {
            let mut buf = [0u8; 5];
            let n = mach_write_compressed(&mut buf, v);
            for cut in 0..n {
                assert_eq!(mach_parse_compressed(&buf[..cut]), None);
            }
        }
    }

    // Reference behaviour on non-canonical input (mach/mach0data.c
    // `mach_parse_compressed`, run on these bytes).
    #[test]
    fn compressed_parse_non_canonical_like_reference() {
        // Any first byte >= 0xF0 is the 5-byte form.
        assert_eq!(
            mach_parse_compressed(&[0xF5, 1, 2, 3, 4]),
            Some((0x0102_0304, 5))
        );
        // A 2-byte encoding of a small value is accepted as is.
        assert_eq!(mach_parse_compressed(&[0x80, 0x05]), Some((5, 2)));
    }

    // (high, low, dulint compressed, much compressed), from the reference
    // `mach_dulint_write_compressed` / `mach_dulint_write_much_compressed`.
    const DULINT_GOLDEN: &[(u32, u32, &str, &str)] = &[
        (0, 0, "0000000000", "00"),
        (0, 0x7F, "000000007f", "7f"),
        (0, 0x1234_5678, "0012345678", "f012345678"),
        (1, 0, "0100000000", "ff0100"),
        (0x7F, 0xFFFF_FFFF, "7fffffffff", "ff7ff0ffffffff"),
        (0x1_2345, 0xABCD_EF01, "c12345abcdef01", "ffc12345f0abcdef01"),
        (
            0xFFFF_FFFF,
            0xFFFF_FFFF,
            "f0ffffffffffffffff",
            "fff0fffffffff0ffffffff",
        ),
    ];

    #[test]
    fn dulint_forms_match_reference_golden() {
        for &(hi, lo, comp, much) in DULINT_GOLDEN {
            let v = ((hi as u64) << 32) | lo as u64;
            let mut buf = [0u8; 11];

            let n = mach_dulint_write_compressed(&mut buf, v);
            assert_eq!(hex(&buf[..n]), comp, "compressed {v:#x}");
            assert_eq!(n, mach_dulint_get_compressed_size(v));
            assert_eq!(mach_dulint_parse_compressed(&buf[..n]), Some((v, n)));
            for cut in 0..n {
                assert_eq!(mach_dulint_parse_compressed(&buf[..cut]), None);
            }

            let n = mach_dulint_write_much_compressed(&mut buf, v);
            assert_eq!(hex(&buf[..n]), much, "much compressed {v:#x}");
            assert_eq!(n, mach_dulint_get_much_compressed_size(v));
            assert_eq!(
                mach_dulint_parse_much_compressed(&buf[..n]),
                Some((v, n))
            );
            for cut in 0..n {
                assert_eq!(
                    mach_dulint_parse_much_compressed(&buf[..cut]),
                    None
                );
            }
        }
    }

    // The reference skips the high part by `mach_get_compressed_size(high)`,
    // not by the bytes it read: C0 00 05 decodes high = 5 (3 bytes) but
    // only 1 byte is skipped. Output of the reference on these bytes.
    #[test]
    fn dulint_parse_non_canonical_like_reference() {
        let b = [0xC0, 0x00, 0x05, 9, 9, 9, 9, 9];
        assert_eq!(
            mach_dulint_parse_compressed(&b),
            Some(((5u64 << 32) | 0x0005_0909, 5))
        );
    }

    #[test]
    fn exhaustive_small_and_boundary_round_trips() {
        let mut vals: Vec<u32> = (0..0x5000).collect();
        for b in [0x80u32, 0x4000, 0x20_0000, 0x1000_0000] {
            vals.extend([b - 2, b - 1, b, b + 1]);
        }
        vals.extend([u32::MAX - 1, u32::MAX]);
        for v in vals {
            let mut buf = [0u8; 5];
            let n = mach_write_compressed(&mut buf, v);
            assert_eq!(mach_parse_compressed(&buf), Some((v, n)));
        }
    }

    #[test]
    fn roundtrip_1_byte() {
        for &v in &[0x00_u8, 0x7F, 0xFF] {
            let mut buf = [0u8; 1];
            mach_write_to_1(&mut buf, v);
            let got = mach_read_from_1(&buf);
            assert_eq!(got, v, "1-byte roundtrip failed for 0x{:02X}", v);
        }
    }

    #[test]
    fn roundtrip_2_bytes() {
        for &v in &[0x0000_u16, 0x1234, 0xABCD, 0xFFFF] {
            let mut buf = [0u8; 2];
            mach_write_to_2(&mut buf, v);
            let got = mach_read_from_2(&buf);
            assert_eq!(got, v, "2-byte roundtrip failed for 0x{:04X}", v);
        }
    }

    #[test]
    fn roundtrip_3_bytes() {
        for &v in &[0x000000_u32, 0x00ABCD, 0x123456, 0xFFFFFF] {
            let mut buf = [0u8; 3];
            mach_write_to_3(&mut buf, v);
            let got = mach_read_from_3(&buf);
            // since write_to_3 only takes low 3 bytes, mask:
            assert_eq!(
                got & 0xFF_FFFF,
                v & 0xFF_FFFF,
                "3-byte roundtrip failed for 0x{:06X}",
                v
            );
        }
    }

    #[test]
    fn roundtrip_4_bytes() {
        for &v in &[0x00000000_u32, 0xDEADBEEF, 0xFFFFFFFF] {
            let mut buf = [0u8; 4];
            mach_write_to_4(&mut buf, v);
            let got = mach_read_from_4(&buf);
            assert_eq!(got, v, "4-byte roundtrip failed for 0x{:08X}", v);
        }
    }

    #[test]
    fn roundtrip_8_bytes() {
        for &v in &[
            0x00000000_00000000_u64,
            0x1122_3344_5566_7788,
            0xFFFF_FFFF_FFFF_FFFF,
        ] {
            let mut buf = [0u8; 8];
            mach_write_to_8(&mut buf, v);
            let got = mach_read_from_8(&buf);
            assert_eq!(got, v, "8-byte roundtrip failed for 0x{:016X}", v);
        }
    }

    mod prop {
        use proptest::prelude::*;

        use crate::mach::mach0data::{
            mach_dulint_parse_compressed, mach_dulint_parse_much_compressed,
            mach_dulint_write_much_compressed, mach_parse_compressed,
            mach_push_compressed, mach_push_dulint_compressed,
            mach_write_compressed,
        };

        proptest! {
            #[test]
            fn compressed_round_trip(
                v in prop_oneof![0u32..0x100, 0u32..0x8000, any::<u32>()],
                tail in proptest::collection::vec(any::<u8>(), 0..8),
            ) {
                let mut buf = Vec::new();
                mach_push_compressed(&mut buf, v);
                let n = buf.len();
                let mut written = [0; 5];
                let len = mach_write_compressed(&mut written, v);
                prop_assert_eq!(&buf, &written[..len]);
                buf.extend_from_slice(&tail);
                prop_assert_eq!(mach_parse_compressed(&buf), Some((v, n)));
            }

            #[test]
            fn dulint_round_trip(v: u64) {
                let mut buf = Vec::new();
                mach_push_dulint_compressed(&mut buf, v);
                prop_assert_eq!(
                    mach_dulint_parse_compressed(&buf),
                    Some((v, buf.len()))
                );
            }

            #[test]
            fn much_compressed_round_trip(v: u64) {
                let mut buf = [0u8; 11];
                let n = mach_dulint_write_much_compressed(&mut buf, v);
                prop_assert_eq!(
                    mach_dulint_parse_much_compressed(&buf[..n]),
                    Some((v, n))
                );
            }

            /// Parsers never panic and never claim more bytes than given.
            #[test]
            fn parsers_are_total(bytes in proptest::collection::vec(any::<u8>(), 0..12)) {
                if let Some((_, n)) = mach_parse_compressed(&bytes) {
                    prop_assert!(n <= bytes.len());
                }
                if let Some((_, n)) = mach_dulint_parse_compressed(&bytes) {
                    prop_assert!(n <= bytes.len());
                }
                let _ = mach_dulint_parse_much_compressed(&bytes);
                let mut b = [0u8; 5];
                let _ = mach_write_compressed(&mut b, bytes.len() as u32);
            }
        }
    }
}
