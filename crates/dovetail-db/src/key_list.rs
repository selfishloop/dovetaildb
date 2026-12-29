//! The keys of a new index while they are sorted.

/// Keys behind each other in large blocks: a memory block of its own for each key would take more than the key.
#[derive(Default)]
pub(crate) struct KeyList {
    /// Growing never copies them.
    blocks: Vec<Vec<u8>>,
    keys: Vec<Slot>,
    /// Of all blocks.
    capacity: usize,
}

struct Slot {
    /// The first bytes behind what all keys begin with. They decide most comparisons without a look at the key.
    prefix: u64,
    block: u32,
    start: u32,
    len: u32,
    has_null: bool,
}

/// Small lists are common: every INSERT of some rows makes one.
const FIRST_BLOCK: usize = 1 << 10;
const MAX_BLOCK: usize = 1 << 20;

impl KeyList {
    pub fn push(&mut self, key: &[u8], has_null: bool) {
        if self.blocks.last().is_none_or(|b| b.capacity() - b.len() < key.len()) {
            let capacity = self.capacity.clamp(FIRST_BLOCK, MAX_BLOCK).max(key.len());
            self.blocks.push(Vec::with_capacity(capacity));
            self.capacity += capacity;
        }
        let block = self.blocks.len() - 1;
        let bytes = &mut self.blocks[block];
        let start = bytes.len();
        bytes.extend_from_slice(key);
        self.keys.push(Slot { prefix: 0, block: block as u32, start: start as u32, len: key.len() as u32, has_null });
    }

    /// In ascending order, each key once.
    pub fn sort(&mut self) {
        dovetail_common::memory::taken(self.capacity + std::mem::size_of_val(&self.keys[..]));
        let blocks = &self.blocks;
        let Some(first) = self.keys.first().map(|k| k.of(blocks)) else { return };
        let shared = self.keys.iter().fold(first.len(), |n, k| first[..n].iter().zip(k.of(blocks)).take_while(|(a, b)| a == b).count());
        for key in &mut self.keys {
            let rest = &key.of(blocks)[shared..];
            let mut prefix = [0; 8];
            let n = rest.len().min(8);
            prefix[..n].copy_from_slice(&rest[..n]);
            key.prefix = u64::from_be_bytes(prefix);
        }
        // A shorter key with the same prefix has zeros there, so equal prefixes say nothing.
        self.keys.sort_unstable_by(|a, b| a.prefix.cmp(&b.prefix).then_with(|| a.of(blocks).cmp(b.of(blocks))));
        self.keys.dedup_by(|a, b| a.prefix == b.prefix && a.of(blocks) == b.of(blocks));
    }

    /// The keys, and whether one of their values is NULL.
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], bool)> {
        self.keys.iter().map(|k| (k.of(&self.blocks), k.has_null))
    }
}

impl Slot {
    #[inline]
    fn of<'a>(&self, blocks: &'a [Vec<u8>]) -> &'a [u8] {
        &blocks[self.block as usize][self.start as usize..][..self.len as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_come_back_in_order_and_once() {
        for start in [&b""[..], b"all begin with this"] {
            check(start);
        }
    }

    fn check(start: &[u8]) {
        let mut keys: Vec<Vec<u8>> = vec![vec![], vec![0], vec![0; 8], vec![0; 9], vec![1; 3], vec![255; 20]];
        let mut x = 1u64;
        for _ in 0..60_000 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let bytes = (x >> 33).to_be_bytes();
            keys.push(bytes[4..][..(x >> 60) as usize % 5].repeat(1 + (x >> 40) as usize % 9));
        }
        keys.push(vec![7; MAX_BLOCK + 5]);
        keys.iter_mut().for_each(|k| *k = [start, &k[..]].concat());
        let mut list = KeyList::default();
        keys.iter().for_each(|k| list.push(k, k.len() % 7 == 3));
        list.sort();
        keys.sort();
        keys.dedup();
        assert!(list.blocks.len() > 5);
        assert!(list.iter().eq(keys.iter().map(|k| (&k[..], k.len() % 7 == 3))));
    }
}
