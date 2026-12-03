//! A fast hasher for the translator's maps, whose keys are small integers and IR values: the multiply-rotate hash rustc
//! uses (FxHash), started from a per-process random seed and finished with MurmurHash3's 64-bit mix, so every bit of
//! the key reaches the bits a table indexes by. Constants carry the title's literals (`k << 16` for any `k`, say), and
//! without the mix those would share their low bits and pile into a few buckets.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;

#[derive(Clone, Copy)]
pub struct Fx(u64);

/// Builds [`Fx`] hashers from the process's seed.
#[derive(Clone, Copy, Default)]
pub struct FxBuild;

impl BuildHasher for FxBuild {
    type Hasher = Fx;

    fn build_hasher(&self) -> Fx {
        static SEED: OnceLock<u64> = OnceLock::new();
        Fx(*SEED.get_or_init(|| std::collections::hash_map::RandomState::new().hash_one(0u64)))
    }
}

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

impl Fx {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(SEED);
    }
}

impl Hasher for Fx {
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for w in words {
            self.add(u64::from_le_bytes(*w));
        }
        for &b in rest {
            self.add(u64::from(b));
        }
    }

    fn write_u8(&mut self, n: u8) {
        self.add(n.into());
    }

    fn write_u16(&mut self, n: u16) {
        self.add(n.into());
    }

    fn write_u32(&mut self, n: u32) {
        self.add(n.into());
    }

    fn write_u64(&mut self, n: u64) {
        self.add(n);
    }

    fn write_usize(&mut self, n: usize) {
        self.add(n as u64);
    }

    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        h ^ (h >> 33)
    }
}

/// A [`HashMap`] with [`Fx`].
pub type FxMap<K, V> = HashMap<K, V, FxBuild>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_that_differ_hash_apart_and_a_map_finds_them() {
        let mut m = FxMap::default();
        for k in 0..10_000u32 {
            m.insert((k as u16, k as usize * 3), k);
        }
        assert!((0..10_000u32).all(|k| m[&(k as u16, k as usize * 3)] == k));
        let h = |v: u64| FxBuild.hash_one(v);
        assert_ne!(h(1), h(2));
        let low: std::collections::HashSet<u64> = (0..4096u64).map(|k| h(k << 16) & 0xFFF).collect();
        assert!(low.len() > 2048, "keys that differ only above bit 16 spread over the low bits: {}", low.len());
    }
}
