//! [`ut_fold_binary`] of a long string in less time, for the page checksum.
//!
//! [`ut_fold_binary`] goes from byte to byte, and each step needs the result
//! of the one before, so the CPU mostly waits. Here the string is cut into 256
//! pieces, which are folded side by side. The result is the same.
//!
//! With the state `f`, the byte `b` and two constants, a step is
//!
//! ```text
//! x  = (f ^ b ^ MASK2) << 8
//! f' = ((x + f) ^ MASK) + b
//! ```
//!
//! A piece can only begin when the state at its start is known, and that is
//! the state at the end of the piece before. But one *bit* of the state at a
//! time, from the lowest up, it can be done. Bit `k` of a sum is the
//! exclusive or of bit `k` of both numbers and of the carry from the bits
//! below. So bit `k` of the step is
//!
//! ```text
//! f'[k] = f[k] ^ flip[k]
//! flip[k] = x[k] ^ c[k] ^ MASK[k] ^ b[k] ^ d[k]
//! ```
//!
//! where `c` are the carries of the first sum and `d` those of the second.
//! `flip[k]` doesn't depend on `f[k]`, nor on a higher bit of `f`: `x[k]` is
//! bit `k - 8` of `f ^ b ^ MASK2`, and the carries come from lower bits. So if
//! the lower bits of the state are known before every byte of the string, all
//! `flip[k]` are too, for all bytes, and in any order.
//!
//! Each byte then either turns bit `k` of the state over or leaves it. A piece
//! turns it over if the number of its bytes that do so is odd, whatever the
//! state at its start is. These answers, one piece after the other, give bit
//! `k` at the start of each piece: exactly, not as a guess. With it, bit `k` is
//! known before every byte, and bit `k + 1` can follow. After bit 31, the state
//! at the end of the last piece is the result.

use crate::ut::ut0rnd::ut_fold_binary;

/// [`ut_fold_binary`], which takes less time for some 4 to 16 KB on a CPU with
/// AVX2.
pub fn ut_fold_binary_long(bytes: &[u8]) -> u32 {
    // Without optimisation, each instruction for a register is a function call,
    // and this would take longer than byte by byte.
    if !cfg!(debug_assertions)
        && let Some(fold) = fold_in_pieces(bytes)
    {
        return fold;
    }
    ut_fold_binary(bytes)
}

/// `None` if the CPU has no AVX2.
fn fold_in_pieces(bytes: &[u8]) -> Option<u32> {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        // SAFETY: the function is safe on every CPU that has AVX2, and this one
        // does.
        return Some(unsafe { avx2::fold(bytes) });
    }
    _ = bytes;
    None
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    use crate::ut::ut0rnd::{
        UT_HASH_RANDOM_MASK, UT_HASH_RANDOM_MASK2, ut_fold_binary,
    };

    /// A register has one bit for each piece.
    const PIECES: usize = 256;
    /// The bytes of a piece. That of a page has 63.
    const MIN_LEN: usize = 16;
    const MAX_LEN: usize = 63;

    /// The module's description explains it, with the same names.
    #[target_feature(enable = "avx2")]
    pub(super) fn fold(bytes: &[u8]) -> u32 {
        let len = bytes.len() / PIECES;
        if !(MIN_LEN..=MAX_LEN).contains(&len) {
            return ut_fold_binary(bytes);
        }
        let (first, pieces) = bytes.split_at(bytes.len() - len * PIECES);
        let start = ut_fold_binary(first);
        let zero = _mm256_setzero_si256();
        // Before bit k, `bits[at][k % 8]` has b[k] of the byte `at` of each
        // piece if k < 8. Later it has bit k - 8 of f ^ b, and b has no such
        // bits any more.
        let mut bits = bits_of(pieces, len);
        let bits = &mut bits[..len];
        // For each byte: c, d, and whether the bytes of its piece up to it turn
        // the bit over.
        let mut sums = [(zero, zero, zero); MAX_LEN];
        let mut end = 0;
        for k in 0..32 {
            let mask2 = match k {
                0..8 => zero,
                _ => everywhere(UT_HASH_RANDOM_MASK2 >> (k - 8)),
            };
            let masks = xor(everywhere(UT_HASH_RANDOM_MASK >> k), mask2);
            let mut turned = zero;
            for (bits, (c, d, turns)) in bits.iter().zip(&mut sums) {
                let flip = xor(xor(bits[k % 8], *c), xor(*d, masks));
                turned = xor(turned, flip);
                *turns = turned;
            }
            let (at_start, last) = starts(turned, start >> k & 1);
            end |= last << k;
            // The bits before a byte, and what the next bits need of them.
            let mut before = at_start;
            for (bits, (c, d, turns)) in bits.iter_mut().zip(&mut sums) {
                let bit = &mut bits[k % 8];
                let after = xor(*turns, at_start);
                // Bit k of (x + f) ^ MASK is `after` without b and d. Its carry
                // with these two is the next d.
                if k < 8 {
                    // x[k] is 0, and so are the carries c.
                    let b = *bit;
                    *d = majority(xor(xor(after, b), *d), b, *d);
                    *bit = xor(before, b);
                } else {
                    // b[k] is 0, so this is (after ^ d) & d.
                    *d = _mm256_andnot_si256(after, *d);
                    *c = majority(xor(*bit, mask2), before, *c);
                    *bit = before;
                }
                before = after;
            }
        }
        end
    }

    /// The state's bit at the start of each piece, and at the end of the last
    /// one: from the bit at the start of the first piece, and from what each
    /// piece does with it.
    #[target_feature(enable = "avx2")]
    fn starts(turned: __m256i, start: u32) -> (__m256i, u32) {
        let mut bit = u64::from(start);
        let words = [
            _mm256_extract_epi64::<0>(turned),
            _mm256_extract_epi64::<1>(turned),
            _mm256_extract_epi64::<2>(turned),
            _mm256_extract_epi64::<3>(turned),
        ];
        let starts = words.map(|word| {
            // Bit i becomes the exclusive or of bits 0 to i.
            let mut ends = word as u64;
            for by in [1, 2, 4, 8, 16, 32] {
                ends ^= ends << by;
            }
            ends ^= bit.wrapping_neg();
            // A piece starts where the one before it ends.
            let starts = ends << 1 | bit;
            bit = ends >> 63;
            starts
        });
        (register(starts), bit as u32)
    }

    /// Bit `i` of `[at][k]` is bit `k` of the byte `at` of piece `i`.
    #[target_feature(enable = "avx2")]
    fn bits_of(pieces: &[u8], len: usize) -> [[__m256i; 8]; MAX_LEN] {
        let mut all = [[[0; PIECES / 32]; 8]; MAX_LEN];
        for (group, pieces) in pieces.chunks_exact(32 * len).enumerate() {
            let word = |piece: usize, at: usize| {
                let word = pieces[piece * len + at..].first_chunk();
                u64::from_le_bytes(*word.expect("8 bytes of a piece"))
            };
            // 16 bytes of 32 pieces at a time. The last ones overlap.
            for from in (0..len).step_by(16) {
                let from = from.min(len - 16);
                let mut rows: [_; 16] = std::array::from_fn(|i| {
                    register([
                        word(i, from),
                        word(i, from + 8),
                        word(i + 16, from),
                        word(i + 16, from + 8),
                    ])
                });
                // After four rounds, row `i` has byte `from + i` of each piece.
                for _ in 0..4 {
                    rows = std::array::from_fn(|i| {
                        let (a, b) = (rows[i / 2], rows[i / 2 + 8]);
                        match i % 2 {
                            0 => _mm256_unpacklo_epi8(a, b),
                            _ => _mm256_unpackhi_epi8(a, b),
                        }
                    });
                }
                for (bits, mut row) in all[from..].iter_mut().zip(rows) {
                    for bit in bits.iter_mut().rev() {
                        // The highest bit of each byte.
                        bit[group] = _mm256_movemask_epi8(row);
                        row = _mm256_add_epi8(row, row);
                    }
                }
            }
        }
        all.map(|bits| {
            bits.map(|[a, b, c, d, e, f, g, h]| {
                _mm256_setr_epi32(a, b, c, d, e, f, g, h)
            })
        })
    }

    /// The first word has the lowest bits.
    #[target_feature(enable = "avx2")]
    fn register(words: [u64; 4]) -> __m256i {
        let [a, b, c, d] = words.map(|word| word as i64);
        _mm256_setr_epi64x(a, b, c, d)
    }

    /// The lowest bit of `bit` for each piece.
    #[target_feature(enable = "avx2")]
    fn everywhere(bit: u32) -> __m256i {
        _mm256_set1_epi32(-((bit & 1) as i32))
    }

    #[target_feature(enable = "avx2")]
    fn xor(a: __m256i, b: __m256i) -> __m256i {
        _mm256_xor_si256(a, b)
    }

    /// The bits that are set in at least two of the three: the carry of a sum.
    #[target_feature(enable = "avx2")]
    fn majority(a: __m256i, b: __m256i, c: __m256i) -> __m256i {
        let both = _mm256_and_si256(a, b);
        let any = _mm256_or_si256(a, b);
        _mm256_or_si256(both, _mm256_and_si256(c, any))
    }
}

#[cfg(test)]
mod tests {
    use rand::{Rng, RngCore, SeedableRng, rngs::StdRng};
    use rstest::rstest;

    use super::*;

    /// What the checksum of a page leaves out of the long part.
    const NOT_IN_BODY: usize = 38 + 8;

    /// Compares with the function of the reference, also what
    /// [`ut_fold_binary_long`] doesn't take in this build or on this CPU.
    #[track_caller]
    fn check(bytes: &[u8]) {
        let want = ut_fold_binary(bytes);
        assert_eq!(ut_fold_binary_long(bytes), want, "{}", bytes.len());
        if let Some(fold) = fold_in_pieces(bytes) {
            assert_eq!(fold, want, "in pieces, {}", bytes.len());
        }
    }

    /// Miri is slow, and there the CPU has no AVX2.
    const fn rounds(n: usize) -> usize {
        if cfg!(miri) { 1 } else { n }
    }

    fn random_bytes(rng: &mut StdRng, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        rng.fill_bytes(&mut bytes);
        bytes
    }

    /// Each page is from another place in random bytes, so at any address.
    #[rstest]
    fn random_pages(#[values(1, 2, 4, 8, 16)] kb: usize) {
        let mut rng = StdRng::seed_from_u64(kb as u64);
        let bytes = random_bytes(&mut rng, 1 << 18);
        let len = kb * 1024 - NOT_IN_BODY;
        for _ in 0..rounds(1000) {
            let at = rng.random_range(0..bytes.len() - len);
            check(&bytes[at..][..len]);
        }
    }

    /// Also those with only zeros and only ones.
    #[rstest]
    fn pages_with_one_value(#[values(1, 2, 4, 8, 16)] kb: usize) {
        for value in (0..=255).rev().take(rounds(256)) {
            check(&vec![value; kb * 1024 - NOT_IN_BODY]);
        }
    }

    #[test]
    fn all_lengths() {
        let bytes = random_bytes(&mut StdRng::seed_from_u64(901), 17_000);
        for len in (0..bytes.len()).step_by(7).take(rounds(9999)) {
            check(&bytes[..len]);
        }
    }

    /// Each bit of the two bytes at every border of a piece, and of the first
    /// and the last bytes of a page.
    #[test]
    fn single_bits() {
        let len = 16_384 - NOT_IN_BODY;
        let mut bytes = random_bytes(&mut StdRng::seed_from_u64(10), len);
        // 210 bytes, and then the pieces.
        let borders = (0..256).flat_map(|i| [209 + i * 63, 210 + i * 63]);
        let places = (0..17).chain(borders).chain(len - 17..len);
        for at in places.take(rounds(999)) {
            for bit in 0..8 {
                bytes[at] ^= 1 << bit;
                check(&bytes);
                bytes[at] ^= 1 << bit;
            }
        }
    }
}
