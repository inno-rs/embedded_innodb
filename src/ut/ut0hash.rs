//! A hash for maps whose keys are numbers of the engine: ids of pages, tables
//! and transactions (`ut_fold_ulint_pair`). `SipHash`, the default, protects
//! against keys that somebody has chosen, and costs far more instructions.

use std::{
    collections::HashMap,
    hash::{BuildHasherDefault, Hasher},
};

/// A map from ids.
pub type IdMap<K, V> = HashMap<K, V, BuildHasherDefault<IdHasher>>;

/// Multiplies each number to 128 bits and folds the halves, so that all bits
/// of the result depend on all of the key.
#[derive(Debug, Default, Clone)]
pub struct IdHasher(u64);

impl Hasher for IdHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b.into());
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.write_u64(i.into());
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        // Not 0 for any small id: the constant is added first.
        let k = (self.0 ^ i).wrapping_add(0x9E37_79B9_7F4A_7C15);
        let m = u128::from(k) * 0xD6E8_FEB8_6659_FD93;
        self.0 = (m >> 64) as u64 ^ m as u64;
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}
