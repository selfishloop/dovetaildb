use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use dovetail_common::{TableId, TxnId};

use crate::lock_manager::FxHasher;
use crate::snapshot::{Snapshot, Timestamp, TxnManager, TxnStatus};

const VERSION_SHARDS: usize = 64;

#[inline]
fn version_shard(table_id: TableId, key: &[u8]) -> usize {
    let mut h = (table_id as u64).wrapping_mul(0x517C_C1B7_2722_0A95);
    for &b in key.iter().take(8) {
        h = h.wrapping_mul(0x100000001b3) ^ (b as u64);
    }
    (h as usize) & (VERSION_SHARDS - 1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum VersionKey {
    Key8(TableId, [u8; 8]),
    Var(TableId, Box<[u8]>),
}

impl Hash for VersionKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            VersionKey::Key8(table_id, key) => {
                state.write_u32(*table_id);
                state.write_u64(u64::from_be_bytes(*key));
            }
            VersionKey::Var(table_id, key) => {
                state.write_u32(*table_id);
                state.write(key);
            }
        }
    }
}

impl VersionKey {
    #[inline]
    fn from_slice(table_id: TableId, key: &[u8]) -> Self {
        if key.len() == 8 {
            let mut arr = [0u8; 8];
            arr.copy_from_slice(key);
            VersionKey::Key8(table_id, arr)
        } else {
            VersionKey::Var(table_id, key.into())
        }
    }
}

/// Historical row version stored out-of-line in RAM (HyPer / Umbra style) so the B+Tree always
/// keeps the latest version in-place for zero-overhead fast-path reads.
#[derive(Debug, Clone)]
pub struct OldVersion {
    pub xmin: TxnId,
    /// Transaction that superseded (updated or deleted) this version.
    pub xmax: TxnId,
    /// Complete encoded row bytes (with xmin/xmax header intact).
    pub row_bytes: Arc<[u8]>,
    /// Position in the shard's `added` list.
    seq: u64,
}

/// The versions of a row, oldest first. Most rows have only one, which needs no memory of its own.
enum Chain {
    One(OldVersion),
    Many(Vec<OldVersion>),
}

impl Chain {
    fn as_slice(&self) -> &[OldVersion] {
        match self {
            Chain::One(version) => std::slice::from_ref(version),
            Chain::Many(versions) => versions,
        }
    }

    fn as_mut_slice(&mut self) -> &mut [OldVersion] {
        match self {
            Chain::One(version) => std::slice::from_mut(version),
            Chain::Many(versions) => versions,
        }
    }

    fn push(&mut self, version: OldVersion) {
        *self = match std::mem::replace(self, Chain::Many(Vec::new())) {
            Chain::One(first) => Chain::Many(vec![first, version]),
            Chain::Many(mut versions) => {
                versions.push(version);
                Chain::Many(versions)
            }
        };
    }

    /// Returns how many versions were removed. The chain may be empty afterwards.
    fn retain(&mut self, keep: impl FnMut(&OldVersion) -> bool) -> usize {
        let before = self.as_slice().len();
        let mut keep = keep;
        match self {
            Chain::One(version) => {
                if !keep(version) {
                    *self = Chain::Many(Vec::new());
                }
            }
            Chain::Many(versions) => versions.retain(keep),
        }
        before - self.as_slice().len()
    }

    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

#[derive(Default)]
struct Shard {
    chains: HashMap<VersionKey, Chain, BuildHasherDefault<FxHasher>>,
    /// Number of versions in `chains`.
    versions: usize,
    /// Versions of rows with 8-byte keys in the order they were added. May still list removed ones.
    added: VecDeque<(u64, TableId, [u8; 8])>,
}

/// Tables with at most this capacity keep their memory when they become empty.
const KEEP_CAPACITY: usize = 128;

impl Shard {
    /// Gives back the memory of a large transaction whose versions are gone.
    fn release_unused(&mut self) {
        if self.chains.capacity() > KEEP_CAPACITY && self.chains.len() < self.chains.capacity() / 8 {
            self.chains.shrink_to(2 * self.chains.len());
        }
        if self.added.capacity() > KEEP_CAPACITY && self.added.len() < self.added.capacity() / 8 {
            self.added.shrink_to(2 * self.added.len());
        }
    }

    fn forget_removed(&mut self) {
        let chains = &self.chains;
        self.added.retain(|&(seq, table_id, key)| {
            chains
                .get(&VersionKey::Key8(table_id, key))
                .is_some_and(|chain| chain.as_slice().iter().any(|v| v.seq == seq))
        });
    }
}

/// Which versions `VersionStore::for_each_added` has already reported.
pub struct VersionPositions([u64; VERSION_SHARDS]);

impl Default for VersionPositions {
    fn default() -> Self {
        Self([0; VERSION_SHARDS])
    }
}

/// Sharded in-memory MVCC version chain store with watermark-based garbage collection.
pub struct VersionStore {
    shards: Vec<RwLock<Shard>>,
    /// Next `seq` of each shard. Changed only while the shard is locked for writing.
    next_seqs: [AtomicU64; VERSION_SHARDS],
    total_versions: AtomicUsize,
    /// Number of versions ever added, incremented after each of them.
    additions: AtomicU64,
    last_gc_watermark: AtomicU64,
    gc_in_progress: AtomicBool,
    /// Incremented before a rollback removes a version.
    rollbacks: AtomicU64,
    /// Rows of autocommit writes that are about to change index entries, or have not committed since.
    index_changes: Mutex<HashMap<u64, (TableId, Vec<[u8; 8]>)>>,
    index_change_count: AtomicUsize,
    next_index_change: AtomicU64,
}

/// Announces that the index entries of some rows are changing, until dropped.
pub struct IndexChange<'a> {
    store: &'a VersionStore,
    id: u64,
}

impl Drop for IndexChange<'_> {
    fn drop(&mut self) {
        self.store.index_changes.lock().unwrap().remove(&self.id);
        self.store.index_change_count.fetch_sub(1, Ordering::Release);
    }
}

impl Default for VersionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl VersionStore {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(VERSION_SHARDS);
        for _ in 0..VERSION_SHARDS {
            shards.push(RwLock::new(Shard::default()));
        }
        Self {
            shards,
            next_seqs: [const { AtomicU64::new(0) }; VERSION_SHARDS],
            total_versions: AtomicUsize::new(0),
            additions: AtomicU64::new(0),
            last_gc_watermark: AtomicU64::new(0),
            gc_in_progress: AtomicBool::new(false),
            rollbacks: AtomicU64::new(0),
            index_changes: Mutex::new(HashMap::new()),
            index_change_count: AtomicUsize::new(0),
            next_index_change: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.total_versions.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Approximate heap bytes currently held by historical MVCC versions across all shards.
    pub fn approx_bytes(&self) -> usize {
        if self.total_versions.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        let mut total = 0usize;
        for shard in &self.shards {
            let shard = shard.read().unwrap();
            total += shard.added.capacity() * std::mem::size_of::<(u64, TableId, [u8; 8])>();
            for (k, chain) in shard.chains.iter() {
                let key_extra = match k {
                    VersionKey::Key8(_, _) => 0,
                    VersionKey::Var(_, v) => v.len(),
                };
                total += std::mem::size_of::<VersionKey>() + key_extra;
                for v in chain.as_slice() {
                    total += std::mem::size_of::<OldVersion>() + v.row_bytes.len();
                }
            }
        }
        total
    }

    /// Adds a superseded row version to the key's version chain.
    pub fn push_old_version(
        &self,
        table_id: TableId,
        key: &[u8],
        xmin: TxnId,
        xmax: TxnId,
        row_bytes: impl Into<Arc<[u8]>>,
    ) {
        let row_bytes = row_bytes.into();
        let shard = version_shard(table_id, key);
        let next_seq = &self.next_seqs[shard];
        let lk = VersionKey::from_slice(table_id, key);
        let mut shard = self.shards[shard].write().unwrap();
        let shard = &mut *shard;
        let seq = next_seq.load(Ordering::Relaxed);
        next_seq.store(seq + 1, Ordering::Release);
        if let VersionKey::Key8(_, key) = lk {
            if shard.added.len() > 2 * shard.versions + 64 {
                shard.forget_removed();
            }
            shard.added.push_back((seq, table_id, key));
        }
        shard.versions += 1;
        let version = OldVersion { xmin, xmax, row_bytes, seq };
        match shard.chains.entry(lk) {
            Entry::Vacant(chain) => {
                chain.insert(Chain::One(version));
            }
            Entry::Occupied(mut chain) => chain.get_mut().push(version),
        }
        self.total_versions.fetch_add(1, Ordering::Relaxed);
        self.additions.fetch_add(1, Ordering::Release);
    }

    /// Drops the version that `xmax` superseded, if no snapshot needs it.
    pub fn drop_version(&self, table_id: TableId, key: &[u8], xmax: TxnId) {
        let lk = VersionKey::from_slice(table_id, key);
        let mut shard = self.shards[version_shard(table_id, key)].write().unwrap();
        let Shard { chains, versions, .. } = &mut *shard;
        let Some(chain) = chains.get_mut(&lk) else {
            return;
        };
        let dropped = chain.retain(|v| v.xmax != xmax);
        if chain.is_empty() {
            chains.remove(&lk);
        }
        *versions -= dropped;
        self.total_versions.fetch_sub(dropped, Ordering::Relaxed);
    }

    /// Removes the most recent version pushed by `aborted_txn_id` (used during `ROLLBACK`).
    pub fn pop_version_by_xmax(
        &self,
        table_id: TableId,
        key: &[u8],
        aborted_txn_id: TxnId,
    ) -> Option<OldVersion> {
        let shard = version_shard(table_id, key);
        let lk = VersionKey::from_slice(table_id, key);
        let mut shard = self.shards[shard].write().unwrap();
        let Shard { chains: map, versions, .. } = &mut *shard;
        self.rollbacks.fetch_add(1, Ordering::Release);
        let popped = if let Some(chain) = map.get_mut(&lk) {
            let newest = chain.as_slice().iter().rfind(|v| v.xmax == aborted_txn_id).cloned();
            if let Some(newest) = &newest {
                chain.retain(|v| v.seq != newest.seq);
            }
            newest
        } else {
            None
        };
        if let Some(chain) = map.get(&lk) {
            if chain.is_empty() {
                map.remove(&lk);
            }
        }
        if popped.is_some() {
            *versions -= 1;
            self.total_versions.fetch_sub(1, Ordering::Relaxed);
        }
        popped
    }

    /// Walks the version chain for `(table_id, key)` to find the exact historical version visible to `snapshot`.
    pub fn find_visible(
        &self,
        table_id: TableId,
        key: &[u8],
        snapshot: &Snapshot,
        txn_mgr: &TxnManager,
    ) -> Option<Vec<u8>> {
        if self.total_versions.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let vis = txn_mgr.visibility_guard();
        let shard = version_shard(table_id, key);
        let lk = VersionKey::from_slice(table_id, key);
        let shard = self.shards[shard].read().unwrap();
        let chain = shard.chains.get(&lk)?;
        for v in chain.as_slice().iter().rev() {
            if vis.is_visible(v.xmin, v.xmax, snapshot) {
                return Some(v.row_bytes.to_vec());
            }
        }
        None
    }

    /// Number of versions removed by rollbacks so far. If it is the same before and after a reader has
    /// looked at an index and at this store, no version moved back into the index unnoticed.
    pub fn rollbacks(&self) -> u64 {
        self.rollbacks.load(Ordering::Acquire)
    }

    /// Replaces the row bytes of every version of `table_id`, for `ALTER TABLE`. Changes nothing if
    /// `convert` fails. Nothing else may use the table meanwhile.
    pub fn convert_rows<E>(
        &self,
        table_id: TableId,
        convert: impl Fn(&[u8]) -> Result<Vec<u8>, E>,
    ) -> Result<(), E> {
        let of_table = |key: &VersionKey| match key {
            VersionKey::Key8(tid, _) | VersionKey::Var(tid, _) => *tid == table_id,
        };
        let mut converted: HashMap<(usize, u64), Vec<u8>> = HashMap::new();
        for (i, shard) in self.shards.iter().enumerate() {
            let shard = shard.read().unwrap();
            for (_, chain) in shard.chains.iter().filter(|(key, _)| of_table(key)) {
                for v in chain.as_slice() {
                    converted.insert((i, v.seq), convert(&v.row_bytes)?);
                }
            }
        }
        for (i, shard) in self.shards.iter().enumerate() {
            for chain in shard.write().unwrap().chains.values_mut() {
                for v in chain.as_mut_slice() {
                    if let Some(row) = converted.remove(&(i, v.seq)) {
                        v.row_bytes = row.into();
                    }
                }
            }
        }
        Ok(())
    }

    /// Key, superseding transaction and row of every version of `table_id` that a rollback may restore.
    pub fn uncommitted_changes(
        &self,
        table_id: TableId,
        txn_mgr: &TxnManager,
    ) -> Vec<([u8; 8], TxnId, Vec<u8>)> {
        let mut found = Vec::new();
        if self.is_empty() {
            return found;
        }
        let vis = txn_mgr.visibility_guard();
        for shard in &self.shards {
            for (key, chain) in &shard.read().unwrap().chains {
                let VersionKey::Key8(tid, key) = key else {
                    continue;
                };
                if *tid != table_id {
                    continue;
                }
                for v in chain.as_slice() {
                    if matches!(vis.status_of(v.xmax), TxnStatus::Active) {
                        found.push((*key, v.xmax, v.row_bytes.to_vec()));
                    }
                }
            }
        }
        found
    }

    /// Number of versions ever added. If it is unchanged, `for_each_added` has nothing new.
    pub fn additions(&self) -> u64 {
        self.additions.load(Ordering::Acquire)
    }

    /// Calls `f` with the versions of `table_id` (8-byte keys) added since the last call with the same
    /// `positions`, except those removed again. No locks are held during the calls. After an error the
    /// next call may repeat some versions.
    pub fn for_each_added<E>(
        &self,
        table_id: TableId,
        positions: &mut VersionPositions,
        mut f: impl FnMut(&[u8; 8], &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut found: Vec<([u8; 8], Arc<[u8]>)> = Vec::new();
        for ((shard, next_seq), position) in
            self.shards.iter().zip(&self.next_seqs).zip(&mut positions.0)
        {
            // Usually only a few shards have new versions, so do not lock the others.
            if next_seq.load(Ordering::Acquire) == *position {
                continue;
            }
            let next = {
                let shard = shard.read().unwrap();
                let start = shard.added.partition_point(|&(seq, ..)| seq < *position);
                for &(seq, tid, key) in shard.added.range(start..) {
                    if tid != table_id {
                        continue;
                    }
                    let chain = shard.chains.get(&VersionKey::Key8(tid, key));
                    if let Some(v) = chain.and_then(|chain| chain.as_slice().iter().find(|v| v.seq == seq)) {
                        found.push((key, v.row_bytes.clone()));
                    }
                }
                next_seq.load(Ordering::Relaxed)
            };
            for (key, row) in found.drain(..) {
                f(&key, &row)?;
            }
            *position = next;
        }
        Ok(())
    }

    /// Calls `f` with those of `keys` that have older versions in `table_id`.
    pub fn for_each_with_versions(
        &self,
        table_id: TableId,
        keys: impl ExactSizeIterator<Item = [u8; 8]>,
        mut f: impl FnMut([u8; 8]),
    ) {
        if self.is_empty() || keys.len() == 0 {
            return;
        }
        if keys.len() <= self.len() {
            for key in keys {
                let shard = self.shards[version_shard(table_id, &key)].read().unwrap();
                if shard.chains.contains_key(&VersionKey::Key8(table_id, key)) {
                    f(key);
                }
            }
            return;
        }
        let mut changed: HashSet<[u8; 8]> = HashSet::new();
        for shard in &self.shards {
            changed.extend(shard.read().unwrap().chains.keys().filter_map(|key| match key {
                VersionKey::Key8(tid, key) if *tid == table_id => Some(*key),
                _ => None,
            }));
        }
        keys.filter(|key| changed.contains(key)).for_each(f);
    }

    /// Announces index changes for `keys`. Autocommit writes commit first and update the indexes
    /// afterwards, so they must call this before they commit.
    pub fn begin_index_change(&self, table_id: TableId, keys: Vec<[u8; 8]>) -> IndexChange<'_> {
        let id = self.next_index_change.fetch_add(1, Ordering::Relaxed);
        self.index_change_count.fetch_add(1, Ordering::Release);
        self.index_changes.lock().unwrap().insert(id, (table_id, keys));
        IndexChange { store: self, id }
    }

    pub fn has_index_changes(&self) -> bool {
        self.index_change_count.load(Ordering::Acquire) != 0
    }

    /// Calls `f` with the rows of `table_id` whose index entries are changing right now.
    pub fn for_each_index_change(&self, table_id: TableId, mut f: impl FnMut(&[u8; 8])) {
        if !self.has_index_changes() {
            return;
        }
        for (tid, keys) in self.index_changes.lock().unwrap().values() {
            if *tid == table_id {
                keys.iter().for_each(&mut f);
            }
        }
    }

    /// Garbage-collects all historical versions whose `xmax` committed strictly before `oldest_needed_ts`.
    /// Returns the number of reclaimed versions.
    pub fn gc(&self, oldest_needed_ts: Timestamp, txn_mgr: &TxnManager) -> usize {
        if self.total_versions.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        let prev_wm = self.last_gc_watermark.load(Ordering::Acquire);
        // Nothing new can be dropped, except versions added since then by writes that had committed
        // before. Look for those only while that is cheap.
        const ALWAYS_COLLECT: usize = 64;
        if oldest_needed_ts <= prev_wm && self.len() > ALWAYS_COLLECT {
            return 0;
        }
        // Prevent 32-thread GC thundering herd across all 64 shards under heavy write concurrency.
        if self
            .gc_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return 0;
        }
        struct GcGuard<'a>(&'a AtomicBool);
        impl Drop for GcGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _gc_guard = GcGuard(&self.gc_in_progress);

        let vis = txn_mgr.visibility_guard();
        let mut reclaimed = 0usize;
        for shard in &self.shards {
            let mut shard = shard.write().unwrap();
            let Shard { chains, versions, added, .. } = &mut *shard;
            if chains.is_empty() {
                added.clear();
                shard.release_unused();
                continue;
            }
            chains.retain(|_, chain| {
                let dropped = chain.retain(|v| match vis.commit_ts_of(v.xmax) {
                    // Version was superseded before every active snapshot -> safe to drop!
                    Some(cts) if cts < oldest_needed_ts => false,
                    _ => true,
                });
                reclaimed += dropped;
                *versions -= dropped;
                !chain.is_empty()
            });
            if chains.is_empty() {
                added.clear();
            }
            shard.release_unused();
        }
        drop(vis);
        if reclaimed > 0 {
            self.total_versions.fetch_sub(reclaimed, Ordering::Relaxed);
        }
        self.last_gc_watermark
            .fetch_max(oldest_needed_ts, Ordering::Release);
        reclaimed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_of_a_row_and_memory_of_large_transactions() {
        let store = VersionStore::new();
        let txns = TxnManager::new(1);
        let key = |i: u64| i.to_be_bytes();
        let old = txns.begin();
        let mut previous = 0;
        let mut readers = Vec::new();
        for value in 0..4u8 {
            let writer = txns.begin();
            store.push_old_version(1, &key(5), previous, writer.txn_id, vec![value]);
            readers.push((value, txns.begin()));
            txns.commit(writer.txn_id);
            previous = writer.txn_id;
        }
        for (value, reader) in &readers {
            assert_eq!(store.find_visible(1, &key(5), reader, &txns), Some(vec![*value]));
        }
        let aborted = txns.begin();
        store.push_old_version(1, &key(5), previous, aborted.txn_id, vec![9]);
        let popped = store.pop_version_by_xmax(1, &key(5), aborted.txn_id).unwrap();
        assert_eq!((&popped.row_bytes[..], store.len()), (&[9][..], 4));
        assert!(store.pop_version_by_xmax(1, &key(5), aborted.txn_id).is_none());
        txns.abort(aborted.txn_id);
        for (_, reader) in &readers {
            txns.end_read_only(reader.txn_id);
        }
        txns.end_read_only(old.txn_id);

        let writer = txns.begin();
        for i in 0..50_000 {
            store.push_old_version(1, &key(i), 0, writer.txn_id, vec![0; 40]);
        }
        txns.commit(writer.txn_id);
        store.gc(txns.oldest_needed_ts(), &txns);
        assert!(store.is_empty());
        for shard in &store.shards {
            let shard = shard.read().unwrap();
            assert!(shard.chains.is_empty());
            assert!(shard.chains.capacity() <= KEEP_CAPACITY && shard.added.capacity() <= KEEP_CAPACITY);
        }
    }
}
