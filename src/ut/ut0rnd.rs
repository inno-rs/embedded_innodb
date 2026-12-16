use rand::{RngCore, SeedableRng, rngs::StdRng};
use xxhash_rust::xxh3::xxh3_64;

/// ref: include/ut0rnd.ic `UT_HASH_RANDOM_MASK`.
pub const UT_HASH_RANDOM_MASK: u32 = 1_463_735_687;
/// ref: include/ut0rnd.ic `UT_HASH_RANDOM_MASK2`.
pub const UT_HASH_RANDOM_MASK2: u32 = 1_653_893_711;

/// Fold a pair of integers.
///
/// ref: include/ut0rnd.ic `ut_fold_ulint_pair`. The reference works on a
/// 64-bit `ulint`, but only `^`, `<<` and `+` are used, so the low 32 bits of
/// the result depend only on the low 32 bits of the inputs; wrapping `u32`
/// arithmetic therefore yields exactly the value the reference produces after
/// its final `& 0xFFFFFFFF` (as done by every checksum caller).
#[inline]
pub fn ut_fold_ulint_pair(n1: u32, n2: u32) -> u32 {
    (((n1 ^ n2 ^ UT_HASH_RANDOM_MASK2) << 8).wrapping_add(n1)
        ^ UT_HASH_RANDOM_MASK)
        .wrapping_add(n2)
}

/// Fold a byte string.
///
/// ref: include/ut0rnd.ic `ut_fold_binary`.
#[inline]
pub fn ut_fold_binary(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0u32, |f, &b| ut_fold_ulint_pair(f, b as u32))
}

/// Generate hash of the buffer.
#[inline]
pub fn ut_fold_string(buf: &[u8]) -> u32 {
    (xxh3_64(buf) & 0xFFFF_FFFF) as u32
}

/// Generate a pseudo-random number based on a seed.
///
/// # Arguments
///
/// * `seed` - A seed value for the random number generator.
///
/// # Returns
///
/// A pseudo-random number generated from the seed.
pub fn ut_next_seed(seed: u64) -> u64 {
    let mut rng = StdRng::seed_from_u64(seed);
    rng.next_u64()
}

#[cfg(test)]
mod tests {
    use crate::ut::ut0rnd::{
        ut_fold_binary, ut_fold_string, ut_fold_ulint_pair,
    };

    // Expected values come from an independent model of the reference
    // formula evaluated with 64-bit `ulint` arithmetic and masked to 32 bits.
    #[test]
    fn fold_ulint_pair_matches_reference_formula() {
        // ((0 ^ 0 ^ M2) << 8) + 0) ^ M) + 0, low 32 bits.
        assert_eq!(ut_fold_ulint_pair(0, 0), 3_277_101_703);
        assert_eq!(ut_fold_ulint_pair(1, 2), 3_277_101_448);
        assert_eq!(
            ut_fold_ulint_pair(0xFFFF_FFFF, 0xFFFF_FFFF),
            3_277_101_943
        );
    }

    #[test]
    fn fold_binary_matches_reference_formula() {
        assert_eq!(ut_fold_binary(b""), 0);
        assert_eq!(ut_fold_binary(&[0]), 3_277_101_703);
        assert_eq!(ut_fold_binary(b"abc"), 1_986_447_289);
        assert_eq!(ut_fold_binary(b"hello world!"), 1_125_115_005);
    }

    #[test]
    fn test_ut_fold_string() {
        let input = b"hello world!";
        let out = ut_fold_string(input);
        assert_eq!(out, 1921993496);
    }
}
