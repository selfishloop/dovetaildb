//! The keys of a new index while they are sorted: in memory up to a limit, then in a temporary file.

use std::cmp::Reverse;
use std::collections::binary_heap::PeekMut;
use std::collections::BinaryHeap;

use dovetail_common::spill::TemporaryFile;
use dovetail_common::{check_query_canceled, DovetailError, Result};

/// Keys behind each other in large blocks: a memory block of its own for each key would take more than the key.
#[derive(Default)]
pub(crate) struct KeyList {
    /// Growing never copies them.
    blocks: Vec<Vec<u8>>,
    keys: Vec<Slot>,
    /// Of all blocks.
    capacity: usize,
    /// Sorted parts that have left the memory.
    file: Option<(TemporaryFile, Vec<Part>)>,
}

/// Where the sorted keys of a part are in the file.
#[derive(Clone, Copy)]
struct Part {
    at: u64,
    end: u64,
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
/// Keys that take more memory are written to a file, as with `maintenance_work_mem` in PostgreSQL.
pub(crate) const MOST_BYTES: usize = if cfg!(debug_assertions) { 1 << 20 } else { 64 << 20 };
/// Keys with more bytes on average are long.
const LONG_KEY: usize = 128;
/// So much of a part is read or written at once.
const PIECE: usize = 128 << 10;
/// So many keys are given at once.
const LIST_KEYS: usize = 16 << 10;
/// The length of a key in the file has this bit if one of its values is NULL.
const HAS_NULL: u32 = 1 << 31;

/// The next key of a part.
struct Source<'f> {
    file: &'f TemporaryFile,
    left: Part,
    piece: Vec<u8>,
    /// How much of `piece` has been used.
    used: usize,
}

impl Source<'_> {
    /// Makes sure that `len` bytes are in `piece`.
    fn need(&mut self, len: usize) -> Result<()> {
        let kept = self.piece.len() - self.used;
        if kept >= len {
            return Ok(());
        }
        self.piece.drain(..self.used);
        self.used = 0;
        let more = (self.left.end - self.left.at).min(PIECE.max(len - kept) as u64) as usize;
        self.piece.resize(kept + more, 0);
        let read = self.file.read_at(&mut self.piece[kept..], self.left.at)?;
        self.left.at += read as u64;
        if read < more || kept + more < len {
            return Err(DovetailError::Corruption("a temporary file is too short".into()));
        }
        Ok(())
    }

    /// Replaces `key` by the next one. Returns `None` at the end, else whether it has a NULL.
    fn next(&mut self, key: &mut Vec<u8>) -> Result<Option<bool>> {
        if self.used == self.piece.len() && self.left.at == self.left.end {
            return Ok(None);
        }
        self.need(4)?;
        let head = u32::from_le_bytes(std::array::from_fn(|i| self.piece[self.used + i]));
        self.used += 4;
        let len = (head & !HAS_NULL) as usize;
        self.need(len)?;
        key.clear();
        key.extend_from_slice(&self.piece[self.used..][..len]);
        self.used += len;
        Ok(Some(head & HAS_NULL != 0))
    }
}

/// Writes a sorted part to the file.
pub(crate) struct PartWriter<'l> {
    file: &'l mut TemporaryFile,
    parts: &'l mut Vec<Part>,
    part: Part,
    piece: Vec<u8>,
}

impl PartWriter<'_> {
    /// `key` may be in several pieces.
    pub fn push(&mut self, key: &[&[u8]], has_null: bool) -> Result<()> {
        let len: usize = key.iter().map(|k| k.len()).sum();
        if self.piece.len() + 4 + len > PIECE {
            check_query_canceled()?;
            self.write()?;
        }
        self.piece.extend_from_slice(&(len as u32 | if has_null { HAS_NULL } else { 0 }).to_le_bytes());
        key.iter().for_each(|k| self.piece.extend_from_slice(k));
        Ok(())
    }

    fn write(&mut self) -> Result<()> {
        self.file.write_at(&self.piece, self.part.end)?;
        self.part.end += self.piece.len() as u64;
        self.piece.clear();
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        self.write()?;
        self.parts.push(self.part);
        Ok(())
    }
}

impl KeyList {
    /// Forgets the keys, but not all of the memory.
    fn clear(&mut self) {
        self.keys.clear();
        self.blocks.drain(..self.blocks.len().saturating_sub(1));
        self.blocks.iter_mut().for_each(Vec::clear);
        self.capacity = self.blocks.iter().map(Vec::capacity).sum();
    }

    pub fn memory(&self) -> usize {
        self.capacity + self.keys.capacity() * std::mem::size_of::<Slot>()
    }

    /// Moves everything to the file if it takes too much memory.
    #[inline]
    pub fn limit(&mut self) -> Result<()> {
        // Long keys are sorted and written quickly, so there is no need for much memory.
        let most = if self.capacity / LONG_KEY > self.keys.len() { MOST_BYTES / 8 } else { MOST_BYTES };
        if self.memory() <= most { Ok(()) } else { self.spill() }
    }

    #[cold]
    fn spill(&mut self) -> Result<()> {
        self.sort();
        let keys = std::mem::take(&mut self.keys);
        let blocks = std::mem::take(&mut self.blocks);
        self.capacity = 0;
        let mut part = self.new_part()?;
        for key in &keys {
            part.push(&[key.of(&blocks)], key.has_null)?;
        }
        part.finish()
    }

    /// For keys that are in order already.
    pub fn new_part(&mut self) -> Result<PartWriter<'_>> {
        let (file, parts) = match &mut self.file {
            Some(file) => file,
            none => none.insert((TemporaryFile::new()?, vec![])),
        };
        let at = parts.last().map_or(0, |part| part.end);
        Ok(PartWriter { file, parts, part: Part { at, end: at }, piece: Vec::with_capacity(PIECE) })
    }

    /// If there are keys in the file.
    pub fn is_spilled(&self) -> bool {
        self.file.is_some()
    }

    /// Gives all keys in ascending order, each once, in one or more lists.
    pub fn in_order(&mut self, f: &mut dyn FnMut(&KeyList) -> Result<()>) -> Result<()> {
        if self.file.is_none() {
            self.sort();
            return f(self);
        }
        if !self.keys.is_empty() {
            self.spill()?;
        }
        let Some((file, parts)) = &self.file else { return Ok(()) };
        let mut sources: Vec<Source> = parts.iter().map(|part| Source { file, left: *part, piece: vec![], used: 0 }).collect();
        /// The first bytes decide most comparisons.
        fn first_bytes(key: &[u8]) -> u128 {
            match key.first_chunk() {
                Some(bytes) => u128::from_be_bytes(*bytes),
                None => {
                    let mut bytes = [0; 16];
                    bytes[..key.len()].copy_from_slice(key);
                    u128::from_be_bytes(bytes)
                }
            }
        }
        // The next key of every part, the smallest one first.
        let mut next = BinaryHeap::new();
        for (i, source) in sources.iter_mut().enumerate() {
            let mut key = vec![];
            if let Some(has_null) = source.next(&mut key)? {
                next.push(Reverse((first_bytes(&key), key, i, has_null)));
            }
        }
        let (mut list, mut last) = (KeyList::default(), None::<Vec<u8>>);
        list.keys.reserve(LIST_KEYS);
        while let Some(mut first) = next.peek_mut() {
            let Reverse((bytes, key, i, has_null)) = &mut *first;
            let before = list.keys.last().map(|k| k.of(&list.blocks)).or(last.as_deref());
            if before != Some(&key[..]) {
                if list.keys.len() >= LIST_KEYS || list.capacity >= 2 * MAX_BLOCK {
                    check_query_canceled()?;
                    f(&list)?;
                    last = list.keys.last().map(|k| k.of(&list.blocks).to_vec());
                    list.clear();
                }
                list.push(key, *has_null);
            }
            match sources[*i].next(key)? {
                Some(is_null) => (*bytes, *has_null) = (first_bytes(key), is_null),
                None => _ = PeekMut::pop(first),
            }
        }
        f(&list)
    }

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
        // The same in parts, some of which have the same keys.
        let mut parts = KeyList::default();
        for (i, k) in keys.iter().chain(&keys[..500]).enumerate() {
            parts.push(k, k.len() % 7 == 3);
            if i % 7_001 == 7_000 {
                parts.spill().unwrap();
            }
        }
        list.sort();
        keys.sort();
        keys.dedup();
        assert!(list.blocks.len() > 5);
        assert!(list.iter().eq(keys.iter().map(|k| (&k[..], k.len() % 7 == 3))));
        let (mut found, mut lists) = (vec![], 0);
        for _ in 0..2 {
            found.clear();
            parts
                .in_order(&mut |list| {
                    lists += 1;
                    found.extend(list.iter().map(|(k, has_null)| (k.to_vec(), has_null)));
                    Ok(())
                })
                .unwrap();
            assert!(found.iter().map(|(k, has_null)| (k, *has_null)).eq(keys.iter().map(|k| (k, k.len() % 7 == 3))));
        }
        assert!(parts.is_spilled() && lists >= 2);
    }
}
