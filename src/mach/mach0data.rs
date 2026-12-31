use crate::ut::ut0dbg::ut_ad;

/// Store 1 byte in the buffer.
///
/// # Arguments
///
/// * `buf` - The buffer to write to.
/// * `val` - The value to write.
///
///
/// Store 1 byte (no endianness issue).
pub fn mach_write_to_1(buf: &mut [u8], val: u8) {
    ut_ad!(!buf.is_empty());
    buf[0] = val;
}

/// Store 2 bytes, most‐significant byte first (big-endian).
pub fn mach_write_to_2(buf: &mut [u8], val: u16) {
    ut_ad!(buf.len() >= 2);
    buf[0] = (val >> 8) as u8;
    buf[1] = val as u8;
}

/// Store 3 bytes, MSB first (big-endian).
pub fn mach_write_to_3(buf: &mut [u8], val: u32) {
    ut_ad!(buf.len() >= 3);
    buf[0] = (val >> 16) as u8;
    buf[1] = (val >> 8) as u8;
    buf[2] = val as u8;
}

/// Store 4 bytes, MSB first (big-endian).
pub fn mach_write_to_4(buf: &mut [u8], val: u32) {
    ut_ad!(buf.len() >= 4);
    buf[0] = (val >> 24) as u8;
    buf[1] = (val >> 16) as u8;
    buf[2] = (val >> 8) as u8;
    buf[3] = val as u8;
}

/// Store 8 bytes, MSB first (big-endian) by two 4-byte calls.
pub fn mach_write_to_8(buf: &mut [u8], val: u64) {
    ut_ad!(buf.len() >= 8);
    let high = (val >> 32) as u32;
    let low = val as u32;
    mach_write_to_4(&mut buf[0..4], high);
    mach_write_to_4(&mut buf[4..8], low);
}

/// Read 1 byte (no endianness issue).
pub fn mach_read_from_1(buf: &[u8]) -> u8 {
    ut_ad!(!buf.is_empty());
    buf[0]
}

/// Read 2 bytes, most-significant byte first (big-endian).
pub fn mach_read_from_2(buf: &[u8]) -> u16 {
    ut_ad!(buf.len() >= 2);
    ((buf[0] as u16) << 8) | (buf[1] as u16)
}

/// Read 3 bytes, MSB first (big-endian).
pub fn mach_read_from_3(buf: &[u8]) -> u32 {
    ut_ad!(buf.len() >= 3);
    ((buf[0] as u32) << 16) | ((buf[1] as u32) << 8) | (buf[2] as u32)
}

/// Read 4 bytes, MSB first (big-endian).
pub fn mach_read_from_4(buf: &[u8]) -> u32 {
    ut_ad!(buf.len() >= 4);
    ((buf[0] as u32) << 24)
        | ((buf[1] as u32) << 16)
        | ((buf[2] as u32) << 8)
        | (buf[3] as u32)
}

/// Read 8 bytes, MSB first (big-endian) by two 4-byte calls.
pub fn mach_read_from_8(buf: &[u8]) -> u64 {
    ut_ad!(buf.len() >= 8);
    let high = mach_read_from_4(&buf[0..4]) as u64;
    let low = mach_read_from_4(&buf[4..8]) as u64;
    (high << 32) | low
}

// Compressed integers.
//
// ref: include/mach0data.ic `mach_write_compressed`,
// `mach_get_compressed_size`, `mach_read_compressed`,
// `mach_dulint_write_compressed`, `mach_dulint_write_much_compressed` and
// mach/mach0data.c `mach_parse_compressed`, `mach_dulint_parse_compressed`.
//
// Embedded InnoDB 1.0.6 has exactly one compressed form per range; the
// "extended" 0xF8/0xFC/0xFE forms of MySQL 8.0 do not exist, so every value
// >= 2^28 (including FIL_NULL and UNIV_SQL_NULL) takes five bytes.
//
// | value range       | bytes | encoding                 |
// |-------------------|-------|--------------------------|
// | `< 0x80`          | 1     | `n`                      |
// | `< 0x4000`        | 2     | `n | 0x8000`             |
// | `< 0x200000`      | 3     | `n | 0xC00000`           |
// | `< 0x10000000`    | 4     | `n | 0xE0000000`         |
// | otherwise         | 5     | `0xF0`, then 4-byte BE n |
//
// The parsers mirror the reference exactly, including how it treats
// non-canonical input: the masks are `0x7FFF`, `0x3FFFFF` and `0x1FFFFFFF`,
// any first byte `>= 0xF0` selects the 5-byte form, and the dulint parsers
// skip the high part by `mach_get_compressed_size(high)` rather than by the
// number of bytes actually read. Every parser is bounds-checked and returns
// `None` when the input is truncated, where the reference returns NULL.

/// Size of `n` in the compressed form (1..=5).
///
/// ref: include/mach0data.ic `mach_get_compressed_size`.
#[inline]
pub const fn mach_get_compressed_size(n: u32) -> usize {
    if n < 0x80 {
        1
    } else if n < 0x4000 {
        2
    } else if n < 0x20_0000 {
        3
    } else if n < 0x1000_0000 {
        4
    } else {
        5
    }
}

/// Write `n` in the compressed form at the start of `buf` and return the
/// number of bytes written (1..=5).
///
/// # Panics
///
/// If `buf` is shorter than [`mach_get_compressed_size`]`(n)`.
///
/// ref: include/mach0data.ic `mach_write_compressed`.
pub fn mach_write_compressed(buf: &mut [u8], n: u32) -> usize {
    match mach_get_compressed_size(n) {
        1 => mach_write_to_1(buf, n as u8),
        2 => mach_write_to_2(buf, (n | 0x8000) as u16),
        3 => mach_write_to_3(buf, n | 0xC0_0000),
        4 => mach_write_to_4(buf, n | 0xE000_0000),
        _ => {
            mach_write_to_1(buf, 0xF0);
            mach_write_to_4(&mut buf[1..], n);
        }
    }
    mach_get_compressed_size(n)
}

/// Append `n` in the compressed form to `out`.
#[inline]
pub fn mach_push_compressed(out: &mut Vec<u8>, n: u32) {
    // Most numbers in the log are small.
    if n < 0x80 {
        return out.push(n as u8);
    }
    let mut b = [0u8; 5];
    let len = mach_write_compressed(&mut b, n);
    // A copy of a fixed length needs no call.
    out.extend_from_slice(&b);
    out.truncate(out.len() - b.len() + len);
}

/// Parse a compressed `u32` at the start of `buf`.
///
/// Returns `(value, bytes consumed)`, or `None` if `buf` is truncated.
///
/// ref: mach/mach0data.c `mach_parse_compressed`.
pub fn mach_parse_compressed(buf: &[u8]) -> Option<(u32, usize)> {
    let flag = *buf.first()?;
    if flag < 0x80 {
        Some((flag as u32, 1))
    } else if flag < 0xC0 {
        let b = buf.get(..2)?;
        Some((mach_read_from_2(b) as u32 & 0x7FFF, 2))
    } else if flag < 0xE0 {
        let b = buf.get(..3)?;
        Some((mach_read_from_3(b) & 0x3F_FFFF, 3))
    } else if flag < 0xF0 {
        let b = buf.get(..4)?;
        Some((mach_read_from_4(b) & 0x1FFF_FFFF, 4))
    } else {
        let b = buf.get(1..5)?;
        Some((mach_read_from_4(b), 5))
    }
}

/// Size of `n` in the dulint compressed form (5..=9).
///
/// ref: include/mach0data.ic `mach_dulint_get_compressed_size`.
#[inline]
pub const fn mach_dulint_get_compressed_size(n: u64) -> usize {
    4 + mach_get_compressed_size((n >> 32) as u32)
}

/// Write `n` as a compressed high half followed by the 4-byte BE low half
/// and return the number of bytes written (5..=9). This is the form of
/// `MLOG_8BYTES` values and of trx ids in redo records.
///
/// # Panics
///
/// If `buf` is shorter than [`mach_dulint_get_compressed_size`]`(n)`.
///
/// ref: include/mach0data.ic `mach_dulint_write_compressed`.
pub fn mach_dulint_write_compressed(buf: &mut [u8], n: u64) -> usize {
    let size = mach_write_compressed(buf, (n >> 32) as u32);
    mach_write_to_4(&mut buf[size..], n as u32);
    size + 4
}

/// Append `n` in the dulint compressed form to `out`.
pub fn mach_push_dulint_compressed(out: &mut Vec<u8>, n: u64) {
    let mut b = [0u8; 9];
    let len = mach_dulint_write_compressed(&mut b, n);
    out.extend_from_slice(&b[..len]);
}

/// Parse a dulint compressed value at the start of `buf`.
///
/// Returns `(value, bytes consumed)`, or `None` if `buf` is truncated. Like
/// the reference, at least 5 bytes are required up front.
///
/// ref: mach/mach0data.c `mach_dulint_parse_compressed`.
pub fn mach_dulint_parse_compressed(buf: &[u8]) -> Option<(u64, usize)> {
    if buf.len() < 5 {
        return None;
    }
    let (high, _) = mach_parse_compressed(buf)?;
    let size = mach_get_compressed_size(high);
    let low = mach_read_from_4(buf.get(size..size + 4)?);
    Some((((high as u64) << 32) | low as u64, size + 4))
}

/// Size of `n` in the dulint "much compressed" form (1..=11).
///
/// ref: include/mach0data.ic `mach_dulint_get_much_compressed_size`.
#[inline]
pub const fn mach_dulint_get_much_compressed_size(n: u64) -> usize {
    let (high, low) = ((n >> 32) as u32, n as u32);
    if high == 0 {
        mach_get_compressed_size(low)
    } else {
        1 + mach_get_compressed_size(high) + mach_get_compressed_size(low)
    }
}

/// Write `n` in the "much compressed" form: `compressed(low)` if the high
/// half is 0, else `0xFF`, `compressed(high)`, `compressed(low)`. Used for
/// undo numbers and table ids in undo records. Returns the number of bytes
/// written (1..=11).
///
/// # Panics
///
/// If `buf` is shorter than
/// [`mach_dulint_get_much_compressed_size`]`(n)`.
///
/// ref: include/mach0data.ic `mach_dulint_write_much_compressed`.
pub fn mach_dulint_write_much_compressed(buf: &mut [u8], n: u64) -> usize {
    let (high, low) = ((n >> 32) as u32, n as u32);
    if high == 0 {
        return mach_write_compressed(buf, low);
    }
    buf[0] = 0xFF;
    let mut size = 1 + mach_write_compressed(&mut buf[1..], high);
    size += mach_write_compressed(&mut buf[size..], low);
    size
}

/// Parse a "much compressed" dulint at the start of `buf`.
///
/// Returns `(value, bytes consumed)`, or `None` if `buf` is truncated. The
/// reference only has the unchecked `mach_dulint_read_much_compressed`; its
/// callers advance by `mach_dulint_get_much_compressed_size(value)`, which
/// is what this returns as the consumed length.
///
/// ref: include/mach0data.ic `mach_dulint_read_much_compressed`.
pub fn mach_dulint_parse_much_compressed(buf: &[u8]) -> Option<(u64, usize)> {
    let (high, size) = if *buf.first()? != 0xFF {
        (0u32, 0usize)
    } else {
        let (high, _) = mach_parse_compressed(buf.get(1..)?)?;
        (high, 1 + mach_get_compressed_size(high))
    };
    let (low, _) = mach_parse_compressed(buf.get(size..)?)?;
    let n = ((high as u64) << 32) | low as u64;
    Some((n, mach_dulint_get_much_compressed_size(n)))
}
