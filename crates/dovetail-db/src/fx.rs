//! A fast hash for keys that nobody can choose to collide on purpose.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

const FACTOR: u64 = 0x517C_C1B7_2722_0A95;
/// Another one for the end, as the same twice spreads keys with some distances badly.
const LAST_FACTOR: u64 = 0x2545_F491_4F6C_DD1D;

#[derive(Default)]
pub(crate) struct FxHasher(u64);

impl Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.write_u64(u64::from_le_bytes(chunk.try_into().unwrap_or_default()));
        }
        chunks.remainder().iter().for_each(|b| self.write_u64(*b as u64));
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(FACTOR);
    }

    fn write_i64(&mut self, n: i64) {
        self.write_u64(n as u64);
    }

    fn finish(&self) -> u64 {
        // A map needs all bits of the key in the low bits, and in the highest ones. The product alone has
        // the last bytes of a key only in its high bits, and those are what differs between row keys.
        let product = self.0 as u128 * LAST_FACTOR as u128;
        product as u64 ^ (product >> 64) as u64
    }
}

pub(crate) type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::hash::{BuildHasher, Hash};

    #[test]
    fn neighbouring_keys_get_different_places() {
        fn places<K: Hash>(keys: impl Iterator<Item = K>) -> (usize, usize) {
            let hasher = BuildHasherDefault::<FxHasher>::default();
            let hashes: Vec<u64> = keys.map(|key| hasher.hash_one(key)).collect();
            let low: HashSet<u64> = hashes.iter().map(|hash| hash % (1 << 16)).collect();
            let high: HashSet<u64> = hashes.iter().map(|hash| hash >> 57).collect();
            (low.len(), high.len())
        }
        const COUNT: u64 = 1 << 16;
        for step in [1, 2, 3, 8, 64, 100, 256, 1000, 4096, 65536] {
            let as_bytes = places((0..COUNT).map(|n| (7u32, (n * step).to_be_bytes())));
            let as_numbers = places((0..COUNT).map(|n| (7u32, n * step)));
            // Hashes by chance would have about 63 % of the places.
            for (low, high) in [as_bytes, as_numbers] {
                assert!(low as u64 > COUNT / 2 && high == 128, "step {step}: {low} places, {high} tags");
            }
        }
    }
}
