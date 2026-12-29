//! A fast hash for short texts. Its start is random, so nobody can prepare keys that collide.

use std::hash::{BuildHasher, Hasher, RandomState};

const FACTOR: u64 = 0x9E37_79B9_7F4A_7C15;

#[derive(Clone, Copy)]
pub struct FastState([u64; 2]);

impl Default for FastState {
    fn default() -> FastState {
        let random = RandomState::new();
        FastState([random.hash_one(1), random.hash_one(2) | 1])
    }
}

impl BuildHasher for FastState {
    type Hasher = FastHasher;

    fn build_hasher(&self) -> FastHasher {
        FastHasher { state: self.0[0], factor: self.0[1] }
    }
}

pub struct FastHasher {
    state: u64,
    factor: u64,
}

fn mix(a: u64, b: u64) -> u64 {
    let product = a as u128 * b as u128;
    product as u64 ^ (product >> 64) as u64
}

impl Hasher for FastHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.write_u64(u64::from_le_bytes(chunk.try_into().unwrap_or_default()));
        }
        let mut last = [0; 8];
        last[..chunks.remainder().len()].copy_from_slice(chunks.remainder());
        self.write_u64(u64::from_le_bytes(last));
        self.write_u64(bytes.len() as u64);
    }

    fn write_u8(&mut self, n: u8) {
        self.state ^= n as u64;
    }

    fn write_u64(&mut self, n: u64) {
        self.state = mix(self.state ^ n, self.factor);
    }

    fn finish(&self) -> u64 {
        mix(self.state, FACTOR)
    }
}

/// For maps by numbers that the database gives itself, which nobody can choose so that they collide.
#[derive(Default)]
pub struct IdHasher(u64);

pub type IdMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<IdHasher>>;

impl Hasher for IdHasher {
    fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|b| self.write_u64(*b as u64));
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = mix(self.0 ^ n ^ FACTOR, FACTOR);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }

    fn write_i64(&mut self, n: i64) {
        self.write_u64(n as u64);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn spreads_similar_texts() {
        let state = FastState::default();
        let texts = (0..20_000).map(|i| format!("key{i}")).chain((0..64).map(|n| "\0".repeat(n)));
        let hashes: Vec<u64> = texts.map(|s| state.hash_one(s.as_str())).collect();
        assert_eq!(hashes.iter().collect::<HashSet<_>>().len(), hashes.len());
        // A table uses the lowest bits and the highest seven.
        assert!(hashes.iter().map(|h| h & 1023).collect::<HashSet<_>>().len() == 1024);
        assert!(hashes.iter().map(|h| h >> 57).collect::<HashSet<_>>().len() == 128);
    }
}
