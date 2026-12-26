//! Zero-dependency, zero-`unsafe`, Miri-clean deterministic `FxHash` (`u32`/`u64`/`usize` fast
//! non-cryptographic hasher) for internal integer-keyed and fixed-digest hot maps.
//!
//! Security & determinism rules:
//! - Use ONLY for internal non-adversarial keys (`u32`, `u64`, `usize`, `NodeId`, `TermId`,
//!   `(usize, usize)`, `[u8; 32]` SHA-256 digests). Keep `std::collections::HashMap` (`RandomState`)
//!   for untrusted external string keys (`Locator`, user paths, query strings).
//! - Never rely on `FxHashMap` iteration order for observable output or tie-breaking (Rule #25);
//!   keep `BTreeMap` or explicit deterministic sorts wherever iteration order matters.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};

const FX_SEED: u64 = 0x517c_c1b7_2722_0a95;

/// Fast deterministic 64-bit multiplicative hasher (0 `unsafe`, endianness-independent).
#[derive(Clone, Copy, Debug, Default)]
pub struct FxHasher {
    hash: u64,
}

impl FxHasher {
    #[inline]
    fn add_word(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(FX_SEED);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let chunk: [u8; 8] = [
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ];
            self.add_word(u64::from_le_bytes(chunk));
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let chunk: [u8; 4] = [bytes[0], bytes[1], bytes[2], bytes[3]];
            self.add_word(u64::from(u32::from_le_bytes(chunk)));
            bytes = &bytes[4..];
        }
        if bytes.len() >= 2 {
            let chunk: [u8; 2] = [bytes[0], bytes[1]];
            self.add_word(u64::from(u16::from_le_bytes(chunk)));
            bytes = &bytes[2..];
        }
        if let Some(&b) = bytes.first() {
            self.add_word(u64::from(b));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_word(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add_word(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_word(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_word(i);
    }

    #[inline]
    fn write_u128(&mut self, i: u128) {
        let b = i.to_le_bytes();
        self.add_word(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]));
        self.add_word(u64::from_le_bytes([
            b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15],
        ]));
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_word(i as u64);
    }

    #[inline]
    fn write_i8(&mut self, i: i8) {
        self.add_word(u64::from(i.cast_unsigned()));
    }

    #[inline]
    fn write_i16(&mut self, i: i16) {
        self.add_word(u64::from(i.cast_unsigned()));
    }

    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.add_word(u64::from(i.cast_unsigned()));
    }

    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.add_word(i.cast_unsigned());
    }

    #[inline]
    fn write_i128(&mut self, i: i128) {
        self.write_u128(i.cast_unsigned());
    }

    #[inline]
    fn write_isize(&mut self, i: isize) {
        self.write_usize(i.cast_unsigned());
    }
}

/// Deterministic [`BuildHasher`] producing [`FxHasher`].
#[derive(Clone, Copy, Debug, Default)]
pub struct FxBuildHasher;

impl BuildHasher for FxBuildHasher {
    type Hasher = FxHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FxHasher::default()
    }
}

/// Fast deterministic `HashMap` backed by [`FxBuildHasher`] for internal integer/digest keys.
pub type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;

/// Fast deterministic `HashSet` backed by [`FxBuildHasher`] for internal integer/digest keys.
pub type FxHashSet<K> = HashSet<K, FxBuildHasher>;

#[inline]
#[must_use]
pub fn fx_hash_map<K, V>() -> FxHashMap<K, V> {
    HashMap::with_hasher(FxBuildHasher)
}

#[inline]
#[must_use]
pub fn fx_hash_map_with_capacity<K, V>(capacity: usize) -> FxHashMap<K, V> {
    HashMap::with_capacity_and_hasher(capacity, FxBuildHasher)
}

#[inline]
#[must_use]
pub fn fx_hash_set<K>() -> FxHashSet<K> {
    HashSet::with_hasher(FxBuildHasher)
}

#[inline]
#[must_use]
pub fn fx_hash_set_with_capacity<K>(capacity: usize) -> FxHashSet<K> {
    HashSet::with_capacity_and_hasher(capacity, FxBuildHasher)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fxhash_is_deterministic_and_handles_all_integer_and_slice_widths() {
        let mut h1 = FxHasher::default();
        h1.write_u32(42);
        h1.write_u64(0xdead_beef_cafe_babe);
        h1.write(b"0123456789abcdef!");

        let mut h2 = FxHasher::default();
        h2.write_u32(42);
        h2.write_u64(0xdead_beef_cafe_babe);
        h2.write(b"0123456789abcdef!");

        assert_eq!(h1.finish(), h2.finish());
        assert_ne!(h1.finish(), 0);

        let mut map = fx_hash_map_with_capacity::<u32, usize>(16);
        let mut set = fx_hash_set_with_capacity::<(usize, usize)>(16);
        for i in 0..32u32 {
            map.insert(i, (i as usize) * 3);
            set.insert((i as usize, i as usize + 1));
        }
        assert_eq!(map.get(&17), Some(&51));
        assert!(set.contains(&(17, 18)));
        assert!(!set.contains(&(18, 17)));
    }
}
