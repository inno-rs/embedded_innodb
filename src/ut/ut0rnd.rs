//! Folding (hashing) and pseudo-random helpers.
//!
//! The fold functions are the 1.0.6 ones, bit for bit, because their values
//! reach the disk: the page checksums (`buf_calc_page_new_checksum` /
//! `buf_calc_page_old_checksum`) and the redo checkpoint checksums
//! (`LOG_CHECKPOINT_CHECKSUM_1/2`) are `ut_fold_binary` sums.
//!
//! The reference computes in a 64-bit `ulint`, but the fold only uses `^`,
//! `<<` and `+`, so the low 32 bits of every result depend only on the low
//! 32 bits of the inputs. Every on-disk use masks the fold to 32 bits
//! (`mach_write_to_4`, or `& 0xFFFFFFFF` when comparing), so wrapping `u32`
//! arithmetic gives exactly the stored values.
//!
//! In-memory hashing (hash-table cell selection, adaptive hash) never reaches
//! the disk and is free to use any hash; such uses must not call these
//! functions expecting 1.0.6's 64-bit values, and [`ut_next_seed`] is an
//! in-memory test helper with no reference counterpart.

use rand::{RngCore, SeedableRng, rngs::StdRng};

/// ref: include/ut0rnd.ic `UT_HASH_RANDOM_MASK`.
pub const UT_HASH_RANDOM_MASK: u32 = 1_463_735_687;
/// ref: include/ut0rnd.ic `UT_HASH_RANDOM_MASK2`.
pub const UT_HASH_RANDOM_MASK2: u32 = 1_653_893_711;

/// Fold a pair of integers (low 32 bits of the reference value).
///
/// ref: include/ut0rnd.ic `ut_fold_ulint_pair`.
#[inline]
pub const fn ut_fold_ulint_pair(n1: u32, n2: u32) -> u32 {
    (((n1 ^ n2 ^ UT_HASH_RANDOM_MASK2) << 8).wrapping_add(n1)
        ^ UT_HASH_RANDOM_MASK)
        .wrapping_add(n2)
}

/// Fold a 64-bit value given as a dulint: `fold_pair(low, high)`.
///
/// ref: include/ut0rnd.ic `ut_fold_dulint`.
#[inline]
pub const fn ut_fold_dulint(d: u64) -> u32 {
    ut_fold_ulint_pair(d as u32, (d >> 32) as u32)
}

/// Fold a byte string.
///
/// ref: include/ut0rnd.ic `ut_fold_binary`.
#[inline]
pub fn ut_fold_binary(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |f, &b| ut_fold_ulint_pair(f, b as u32))
}

/// [`ut_fold_binary`] of `N` byte strings with the same length.
///
/// In one string, each step needs the result of the one before. Those of
/// different strings don't need each other, so the compiler does them at once.
/// Whether it does depends on the exact form of this function: look at the
/// instructions of a release build after a change.
#[inline(never)]
pub fn ut_fold_binary_all<const N: usize>(all: [&[u8]; N]) -> [u32; N] {
    let len = all[0].len();
    assert!(all.iter().all(|bytes| bytes.len() == len));
    // The compiler knows from this that the index is in range.
    let all = all.map(|bytes| &bytes[..len]);
    let mut folds = [0u32; N];
    for at in 0..len {
        // Not a `for` loop, which takes twice as long in a debug build.
        let mut i = 0;
        while i < N {
            folds[i] = ut_fold_ulint_pair(folds[i], all[i][at] as u32);
            i += 1;
        }
    }
    folds
}

/// Fold a character string (the bytes before any NUL; pass the string
/// without its terminator).
///
/// The reference converts each `char` to `ulint`, so the result depends on
/// whether `char` is signed. This follows the signed-`char` ABIs the
/// reference is normally built on (x86-64, and arm64 macOS): bytes `>= 0x80`
/// are sign-extended. The value is only used for in-memory hash tables
/// (dictionary caches), never stored on disk.
///
/// ref: include/ut0rnd.ic `ut_fold_string`.
#[inline]
pub fn ut_fold_string(s: &[u8]) -> u32 {
    s.iter()
        .take_while(|&&b| b != 0)
        .fold(0u32, |f, &b| ut_fold_ulint_pair(f, b as i8 as i32 as u32))
}

/// Generate a pseudo-random number based on a seed (test helper; no
/// reference counterpart).
pub fn ut_next_seed(seed: u64) -> u64 {
    let mut rng = StdRng::seed_from_u64(seed);
    rng.next_u64()
}

#[cfg(test)]
mod tests {
    use rand::{RngCore, SeedableRng, rngs::StdRng};

    use crate::ut::ut0rnd::{
        ut_fold_binary, ut_fold_binary_all, ut_fold_dulint, ut_fold_string,
        ut_fold_ulint_pair,
    };

    // Golden values from the compiled 1.0.6 reference functions
    // (include/ut0rnd.ic), masked to 32 bits.
    #[test]
    fn fold_ulint_pair_matches_reference() {
        assert_eq!(ut_fold_ulint_pair(0, 0), 0xC354_9A87);
        assert_eq!(ut_fold_ulint_pair(1, 2), 0xC354_9988);
        assert_eq!(
            ut_fold_ulint_pair(0xFFFF_FFFF, 0xFFFF_FFFF),
            3_277_101_943
        );
    }

    #[test]
    fn fold_binary_matches_reference() {
        assert_eq!(ut_fold_binary(b""), 0);
        assert_eq!(ut_fold_binary(&[0]), 3_277_101_703);
        assert_eq!(ut_fold_binary(b"abc"), 1_986_447_289);
        assert_eq!(ut_fold_binary(b"hello world!"), 0x430F_E47D);
    }

    #[test]
    fn strings_folded_together_match_single_ones() {
        fn check<const N: usize>(rng: &mut StdRng) {
            for len in (0..70).chain([507, 16_338]) {
                // They begin anywhere in memory.
                let mut buf = vec![0u8; (len + 7) * N + 1];
                rng.fill_bytes(&mut buf);
                if len % 4 == 1 {
                    buf.fill(0xFF);
                }
                let all = std::array::from_fn(|i| {
                    let at = i * (len + 7) + i % 2;
                    &buf[at..at + len]
                });
                let want = all.map(ut_fold_binary);
                assert_eq!(ut_fold_binary_all::<N>(all), want, "{N} of {len}");
            }
        }
        let mut rng = StdRng::seed_from_u64(901);
        check::<1>(&mut rng);
        check::<3>(&mut rng);
        check::<8>(&mut rng);
    }

    #[test]
    #[should_panic]
    fn strings_folded_together_have_one_length() {
        ut_fold_binary_all([b"abc", b"ab"]);
    }

    #[test]
    fn fold_string_matches_reference() {
        assert_eq!(ut_fold_string(b"hello world!"), 0x430F_E47D);
        // Stops at NUL like the C string it models.
        assert_eq!(ut_fold_string(b"hello world!\0junk"), 0x430F_E47D);
        // Signed char: 0xE9 is folded as -23.
        assert_eq!(ut_fold_string(b"SYS_TABLES\xE9"), 0xD5BF_0789);
    }

    #[test]
    fn fold_dulint_matches_reference() {
        assert_eq!(ut_fold_dulint(0x1_2345_ABCD_EF01), 0x534E_52CB);
    }
}
