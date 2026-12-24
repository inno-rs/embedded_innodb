//! Character-set aware type helpers of `data/data0type.c` and the
//! charset hooks of `api/api0ucode.c` they call.
//!
//! The embedded 1.0.6 build has no character-set library:
//! `ib_ucode_get_charset` returns NULL for every charset-collation code,
//! so `dtype_get_mblen` (see [`crate::dict::dict0mem::dtype_get_mblen`])
//! gives `mbminlen = mbmaxlen = 0` for every column, and
//! `ib_ucode_get_storage_size` returns `min(prefix_len, str_len)`. A
//! column prefix is therefore always a byte prefix, even if it cuts a
//! UTF-8 sequence in two; this module reproduces that, including for
//! columns that claim a multi-byte charset (`mbminlen != mbmaxlen`).

/// `ib_ucode_get_storage_size`: the number of bytes of the characters of
/// `str` (of `str_len` bytes) that fit into `prefix_len` bytes. The
/// charset is always NULL in the embedded build and 1.0.6 returns
/// `ut_min(prefix_len, str_len)` without looking at the string.
// ref: api/api0ucode.c ib_ucode_get_storage_size
pub fn ib_ucode_get_storage_size(
    prefix_len: usize,
    str_len: usize,
    _str: &[u8],
) -> usize {
    prefix_len.min(str_len)
}

/// `dtype_get_at_most_n_mbchars`: how many bytes the first characters of
/// `str` occupy, for a prefix of `prefix_len` bytes (the prefix length in
/// characters times `mbmaxlen`); at most `data_len`. For a multi-byte
/// charset (`mbminlen != mbmaxlen`) 1.0.6 asks the charset
/// (`ib_ucode_get_storage_size`), otherwise it cuts at `prefix_len`;
/// both give `min(prefix_len, data_len)` in the embedded build.
///
/// `data_len` must not be `UNIV_SQL_NULL`, and for a multi-byte charset
/// `prefix_len` must be a multiple of `mbmaxlen` (both `ut_a` in 1.0.6).
// ref: data/data0type.c dtype_get_at_most_n_mbchars
pub fn dtype_get_at_most_n_mbchars(
    _prtype: u32,
    mbminlen: u32,
    mbmaxlen: u32,
    prefix_len: usize,
    data_len: usize,
    str: &[u8],
) -> usize {
    assert_ne!(data_len, crate::innodb::innodb0types::UNIV_SQL_NULL);
    debug_assert!(
        mbmaxlen == 0 || prefix_len.is_multiple_of(mbmaxlen as usize)
    );
    if mbminlen != mbmaxlen {
        assert!(mbmaxlen != 0 && prefix_len.is_multiple_of(mbmaxlen as usize));
        // `ib_ucode_get_charset(dtype_get_charset_coll(prtype))` is NULL.
        return ib_ucode_get_storage_size(prefix_len, data_len, str);
    }
    prefix_len.min(data_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::data0types::DATA_ENGLISH;

    /// Single-byte (and charset-less) columns: a byte prefix, capped by
    /// the data length.
    #[test]
    fn single_byte_prefix() {
        let s = b"abcdefgh";
        for (mb, prefix, len, want) in [
            (0, 3, 8, 3),
            (0, 8, 8, 8),
            (0, 10, 8, 8),
            (0, 0, 8, 0),
            (1, 4, 2, 2),
            (2, 4, 8, 4),
        ] {
            assert_eq!(
                dtype_get_at_most_n_mbchars(
                    DATA_ENGLISH as u32,
                    mb,
                    mb,
                    prefix,
                    len,
                    &s[..len]
                ),
                want
            );
        }
    }

    /// A UTF-8 column (mbminlen 1, mbmaxlen 3, as MySQL's utf8 would
    /// declare): 1.0.6 embedded still cuts at the byte prefix, in the
    /// middle of a character if need be ("é" is 0xC3 0xA9, "€" is
    /// 0xE2 0x82 0xAC).
    #[test]
    fn multi_byte_prefix_is_a_byte_prefix() {
        let s = "é€€".as_bytes();
        assert_eq!(s.len(), 8);
        // Charset-collation code 33 (utf8_general_ci) in prtype.
        let utf8 = 33u32 << 16;
        for (prefix, want) in [(3, 3), (6, 6), (9, 8), (0, 0)] {
            assert_eq!(
                dtype_get_at_most_n_mbchars(utf8, 1, 3, prefix, s.len(), s),
                want
            );
        }
        // A 3-byte prefix ends inside the first "€".
        let n = dtype_get_at_most_n_mbchars(utf8, 1, 3, 3, s.len(), s);
        assert_eq!(&s[..n], &[0xC3, 0xA9, 0xE2]);
        assert!(std::str::from_utf8(&s[..n]).is_err());
        assert_eq!(ib_ucode_get_storage_size(6, 4, s), 4);
    }

    #[test]
    #[should_panic]
    fn sql_null_is_rejected() {
        dtype_get_at_most_n_mbchars(
            0,
            0,
            0,
            3,
            crate::innodb::innodb0types::UNIV_SQL_NULL,
            b"",
        );
    }
}
