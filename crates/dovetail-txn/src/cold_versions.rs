//! Old row versions that take too much memory, in temporary files.
//!
//! Each move writes a segment: versions sorted by table and key, in blocks of a few KiB. Memory keeps the
//! first key of every block and a filter that tells which rows are surely not in the segment. A segment
//! never changes, and is dropped as a whole when no snapshot needs any of its versions.

use std::collections::BTreeSet;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use dovetail_common::spill::TemporaryFile;
use dovetail_common::{TableId, TxnId};

use crate::snapshot::Timestamp;

/// A block is complete when it has so many bytes.
const BLOCK_BYTES: usize = 8 << 10;
/// So many blocks are read at once when a scan needs one after the other.
const MOST_BLOCKS: usize = 8;
/// For so many readers at different places a segment keeps what they have read last.
const MOST_RECENT: usize = 8;
/// So much is written at once.
const WRITE_BYTES: usize = 256 << 10;
const FILTER_BITS: usize = 10;
const FILTER_PROBES: u64 = 6;

/// A version of a row.
pub(crate) struct Version<'a> {
    pub table_id: TableId,
    pub key: &'a [u8],
    pub xmin: TxnId,
    pub xmax: TxnId,
    pub seq: u64,
    pub row: &'a [u8],
}

const HEADER: usize = 4 + 8 + 8 + 8 + 4 + 4;

impl<'a> Version<'a> {
    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.table_id.to_le_bytes());
        out.extend_from_slice(&self.xmin.to_le_bytes());
        out.extend_from_slice(&self.xmax.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&(self.key.len() as u32).to_le_bytes());
        out.extend_from_slice(&(self.row.len() as u32).to_le_bytes());
        out.extend_from_slice(self.key);
        out.extend_from_slice(self.row);
    }

    /// The first version in `bytes`, which are then those behind it.
    fn read(bytes: &mut &'a [u8]) -> io::Result<Version<'a>> {
        let mut take = |len: usize| {
            let (part, rest) = bytes.split_at_checked(len).ok_or(io::ErrorKind::InvalidData)?;
            *bytes = rest;
            Ok::<_, io::Error>(part)
        };
        let header: [u8; HEADER] = take(HEADER)?.try_into().map_err(|_| io::ErrorKind::InvalidData)?;
        let number = |at: usize, len: usize| {
            header[at..at + len].iter().rev().fold(0u64, |n, byte| n << 8 | *byte as u64)
        };
        let key = take(number(28, 4) as usize)?;
        let row = take(number(32, 4) as usize)?;
        Ok(Version { table_id: number(0, 4) as TableId, xmin: number(4, 8), xmax: number(12, 8), seq: number(20, 8), key, row })
    }
}

/// A temporary file with the segments of several moves.
pub(crate) struct ColdFile(RwLock<TemporaryFile>);

impl ColdFile {
    pub fn new(dir: &Path) -> io::Result<ColdFile> {
        Ok(ColdFile(RwLock::new(TemporaryFile::new_in(dir)?)))
    }

    pub fn write(&self, bytes: &[u8], at: u64) -> io::Result<()> {
        self.0.write().unwrap_or_else(|e| e.into_inner()).write_at(bytes, at)
    }

    pub fn read(&self, out: &mut [u8], at: u64) -> io::Result<()> {
        match self.0.read().unwrap_or_else(|e| e.into_inner()).read_at(out, at)? {
            count if count == out.len() => Ok(()),
            _ => Err(io::ErrorKind::UnexpectedEof.into()),
        }
    }
}

/// Which versions a segment has.
pub(crate) enum Source {
    /// Of these shards, starting with the first: up to these `seq`s.
    Shards(usize, Vec<u64>),
    /// All of the run with this number, which had so many versions with those that were taken back.
    Run(u64, usize),
}

struct Block {
    table_id: TableId,
    key: Box<[u8]>,
    at: u64,
    len: usize,
}

pub(crate) struct Segment {
    pub id: u64,
    pub source: Source,
    pub count: usize,
    pub bytes: u64,
    /// When the first of the versions was created and the last one superseded.
    pub created: Timestamp,
    pub superseded: Timestamp,
    tables: BTreeSet<TableId>,
    file: Arc<ColdFile>,
    blocks: Vec<Block>,
    filter: Vec<u64>,
    /// What was read last, the latest first: a scan of the table asks for one key after the other, and
    /// several threads do so at different places.
    recent: Mutex<Vec<Recent>>,
}

/// Some neighbouring blocks.
struct Recent {
    blocks: Range<usize>,
    bytes: Arc<Vec<u8>>,
    /// Where the first version of the last key that was asked for is, or would be: in this block at this byte.
    place: (usize, usize),
}

pub(crate) fn hash_of(table_id: TableId, key: &[u8]) -> u64 {
    let mut hash = (table_id as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for part in key.chunks(8) {
        let mut word = [0; 8];
        word[..part.len()].copy_from_slice(part);
        hash = (hash ^ u64::from_le_bytes(word)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        hash ^= hash >> 29;
    }
    hash = hash.wrapping_mul(0x94D0_49BB_1331_11EB);
    hash ^ hash >> 32
}

fn probes(hash: u64, words: usize) -> impl Iterator<Item = (usize, u64)> {
    let step = hash.rotate_left(32) | 1;
    (0..FILTER_PROBES).map(move |i| {
        let bit = hash.wrapping_add(i.wrapping_mul(step)) % (words as u64 * 64);
        ((bit / 64) as usize, 1 << (bit % 64))
    })
}

impl Segment {
    /// Writes versions, sorted by table and key, to a place of the file. `committed` gives the time when a
    /// transaction did.
    pub fn write<'a>(
        id: u64,
        source: Source,
        file: &Arc<ColdFile>,
        start: u64,
        versions: impl Iterator<Item = Version<'a>>,
        committed: impl Fn(TxnId) -> Timestamp,
    ) -> io::Result<Segment> {
        let (mut buffer, mut written) = (Vec::with_capacity(WRITE_BYTES + BLOCK_BYTES), start);
        let mut blocks: Vec<Block> = vec![];
        let (mut hashes, mut tables) = (vec![], BTreeSet::new());
        let (mut created, mut superseded) = (Timestamp::MAX, 0);
        for version in versions {
            let at = written + buffer.len() as u64;
            let is_full = blocks.last().is_none_or(|block| at - block.at >= BLOCK_BYTES as u64);
            if is_full {
                if buffer.len() >= WRITE_BYTES {
                    file.write(&buffer, written)?;
                    written = at;
                    buffer.clear();
                }
                blocks.push(Block { table_id: version.table_id, key: version.key.into(), at, len: 0 });
            }
            version.write(&mut buffer);
            if let Some(block) = blocks.last_mut() {
                block.len = (written + buffer.len() as u64 - block.at) as usize;
            }
            hashes.push(hash_of(version.table_id, version.key));
            tables.insert(version.table_id);
            created = created.min(committed(version.xmin));
            superseded = superseded.max(committed(version.xmax));
        }
        file.write(&buffer, written)?;
        let mut filter = vec![0u64; (hashes.len() * FILTER_BITS).div_ceil(64).max(1)];
        for hash in &hashes {
            for (word, bit) in probes(*hash, filter.len()) {
                filter[word] |= bit;
            }
        }
        Ok(Segment {
            id,
            source,
            count: hashes.len(),
            bytes: written + buffer.len() as u64 - start,
            created,
            superseded,
            tables,
            file: file.clone(),
            blocks,
            filter,
            recent: Mutex::default(),
        })
    }

    pub fn has_table(&self, table_id: TableId) -> bool {
        self.tables.contains(&table_id)
    }

    /// `false` if no version of the row is here. `hash` is that of `hash_of`.
    pub fn may_have(&self, hash: u64) -> bool {
        probes(hash, self.filter.len()).all(|(word, bit)| self.filter[word] & bit != 0)
    }

    pub fn memory(&self) -> usize {
        let keys: usize = self.blocks.iter().map(|block| std::mem::size_of::<Block>() + block.key.len()).sum();
        keys + self.filter.len() * 8
    }

    fn recent(&self) -> MutexGuard<'_, Vec<Recent>> {
        self.recent.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Memory with this block, where it is there, and where the last search ended if that was in this block.
    fn block(&self, i: usize) -> io::Result<(Arc<Vec<u8>>, Range<usize>, usize)> {
        let part = |blocks: &Range<usize>| {
            let start = (self.blocks[i].at - self.blocks[blocks.start].at) as usize;
            start..start + self.blocks[i].len
        };
        let mut count = 1;
        {
            let mut all = self.recent();
            if let Some(recent) = all.iter().find(|recent| recent.blocks.contains(&i)) {
                let place = if recent.place.0 == i { recent.place.1 } else { 0 };
                return Ok((recent.bytes.clone(), part(&recent.blocks), place));
            }
            if let Some(at) = all.iter().position(|recent| recent.blocks.end == i) {
                // Somebody reads one after the other, and does not need these any more.
                count = (all.remove(at).blocks.len() * 2).min(MOST_BLOCKS);
            }
        }
        let blocks = i..(i + count).min(self.blocks.len());
        let last = &self.blocks[blocks.end - 1];
        let mut bytes = vec![0; (last.at - self.blocks[i].at) as usize + last.len];
        self.file.read(&mut bytes, self.blocks[i].at)?;
        let (bytes, part) = (Arc::new(bytes), part(&blocks));
        let mut all = self.recent();
        all.truncate(MOST_RECENT - 1);
        all.insert(0, Recent { blocks, bytes: bytes.clone(), place: (i, 0) });
        Ok((bytes, part, 0))
    }

    /// Calls `f` with the versions of a row until it returns `true`.
    pub fn find(&self, table_id: TableId, key: &[u8], mut f: impl FnMut(&Version) -> bool) -> io::Result<()> {
        // The first versions of the row may be at the end of the block before.
        let first = self.blocks.partition_point(|block| (block.table_id, &block.key[..]) < (table_id, key));
        for i in first.saturating_sub(1)..self.blocks.len() {
            let block = &self.blocks[i];
            if (block.table_id, &block.key[..]) > (table_id, key) {
                break;
            }
            let (bytes, part, place) = self.block(i)?;
            let bytes = &bytes[part];
            let mut rest = &bytes[place..];
            if place > 0 {
                // That key may be behind this one.
                let version = Version::read(&mut rest)?;
                let is_before = (version.table_id, version.key) <= (table_id, key);
                rest = if is_before { &bytes[place..] } else { bytes };
            }
            let mut is_found = false;
            while !rest.is_empty() {
                let at = bytes.len() - rest.len();
                let version = Version::read(&mut rest)?;
                let order = (version.table_id, version.key).cmp(&(table_id, key));
                if order.is_lt() {
                    continue;
                }
                if !is_found {
                    is_found = true;
                    if let Some(recent) = self.recent().iter_mut().find(|recent| recent.blocks.contains(&i)) {
                        recent.place = (i, at);
                    }
                }
                if order.is_gt() || f(&version) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Calls `f` with the versions of a table.
    pub fn for_each<E: From<io::Error>>(
        &self,
        table_id: TableId,
        mut f: impl FnMut(&Version) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut bytes = vec![];
        let first = self.blocks.partition_point(|block| block.table_id < table_id);
        for block in self.blocks[first.saturating_sub(1)..].iter().take_while(|block| block.table_id <= table_id) {
            bytes.resize(block.len, 0);
            self.file.read(&mut bytes, block.at)?;
            let mut rest = &bytes[..];
            while !rest.is_empty() {
                let version = Version::read(&mut rest)?;
                if version.table_id == table_id {
                    f(&version)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn several_readers_find_all_versions_of_every_row() {
        const ROWS: u64 = 20_000;
        // Up to 40 versions of a row, which then fill more than one block; every seventh row has none.
        let versions_of = |n: u64| if n % 7 == 0 { 0 } else if n % 500 == 1 { 40 } else { n % 3 + 1 };
        let row = |n: u64, v: u64| vec![(n + v) as u8; (n * 31 % 900) as usize];
        let all: Vec<([u8; 8], u64, Vec<u8>)> =
            (0..ROWS).flat_map(|n| (0..versions_of(n)).map(move |v| (n.to_be_bytes(), v, row(n, v)))).collect();
        let file = Arc::new(ColdFile::new(&std::env::temp_dir()).unwrap());
        let versions = all.iter().map(|(key, v, row)| Version { table_id: 5, key, xmin: *v, xmax: *v + 1, seq: *v, row });
        let segment = Segment::write(1, Source::Run(1, all.len()), &file, 0, versions, |id| id).unwrap();
        let check = |n: u64| {
            let mut found = vec![];
            segment
                .find(5, &n.to_be_bytes(), |v| {
                    assert_eq!(v.row, row(n, v.seq));
                    found.push(v.seq);
                    false
                })
                .unwrap();
            assert_eq!(found, (0..versions_of(n)).collect::<Vec<_>>(), "row {n}");
        };
        // More readers than there are places, at the same and at different rows, up, down and anywhere.
        std::thread::scope(|scope| {
            for reader in 0..12u64 {
                let check = &check;
                scope.spawn(move || match reader % 4 {
                    0 => (0..ROWS).for_each(check),
                    1 => (reader * 1500..ROWS).step_by(3).for_each(check),
                    2 => (0..ROWS).rev().step_by(5).for_each(check),
                    _ => (0..ROWS / 4).map(|i| i * 7919 % ROWS).for_each(check),
                });
            }
        });
        for (table, n) in [(4, 1u64), (6, 1), (5, ROWS + 5)] {
            segment.find(table, &n.to_be_bytes(), |_| panic!("not there")).unwrap();
        }
    }
}
