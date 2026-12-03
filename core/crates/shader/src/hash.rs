//! A fast hasher for the translator's own maps, whose keys are small integers and IR values it made itself: the
//! multiply-rotate hash rustc uses (FxHash). Never for keys a title controls.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

#[derive(Default, Clone, Copy)]
pub struct Fx(u64);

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
        self.0
    }
}

/// A [`HashMap`] with [`Fx`].
pub type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;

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
        let h = |v: u64| {
            let mut f = Fx::default();
            f.write_u64(v);
            f.finish()
        };
        assert_ne!(h(1), h(2));
    }
}
