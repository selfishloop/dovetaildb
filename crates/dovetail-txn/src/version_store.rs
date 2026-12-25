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
            Chain::Many(versions) => {
                versions.retain(keep);
                if versions.len() == 1 {
                    *self = Chain::One(versions.remove(0));
                }
            }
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

/// Rows of one table that one transaction changed in key order. Takes the row and 20 bytes for each
/// version, and is dropped as a whole.
struct Run {
    id: u64,
    table_id: TableId,
    xmax: TxnId,
    /// Ascending.
    keys: Vec<[u8; 8]>,
    /// `REMOVED` if a rollback took the version back.
    xmins: Vec<TxnId>,
    /// Where each row ends in `rows`.
    ends: Vec<u32>,
    rows: Vec<u8>,
    /// Versions that are not removed.
    left: usize,
    /// How many entries there are up to the last one that is not removed.
    end: usize,
}

const REMOVED: TxnId = TxnId::MAX;

impl Run {
    const MAX_VERSIONS: usize = 16 * 1024;
    const MAX_BYTES: usize = 2 * 1024 * 1024;

    fn row(&self, i: usize) -> &[u8] {
        let start = i.checked_sub(1).map_or(0, |previous| self.ends[previous] as usize);
        &self.rows[start..self.ends[i] as usize]
    }

    fn takes(&self, key: &[u8; 8], len: usize) -> bool {
        self.keys.len() < Self::MAX_VERSIONS
            && self.rows.len() + len <= Self::MAX_BYTES
            && self.keys.last().is_none_or(|last| u64::from_be_bytes(*last) < u64::from_be_bytes(*key))
    }

    fn position(&self, table_id: TableId, key: &[u8; 8]) -> Option<usize> {
        if self.table_id != table_id || self.keys.last()? < key || &self.keys[0] > key {
            return None;
        }
        let i = self.keys.binary_search(key).ok()?;
        (self.xmins[i] != REMOVED).then_some(i)
    }

    fn present(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.keys.len()).filter(|&i| self.xmins[i] != REMOVED)
    }
}

/// Which versions `VersionStore::for_each_added` has already reported.
pub struct VersionPositions {
    shards: [u64; VERSION_SHARDS],
    /// Number of versions by run.
    runs: HashMap<u64, usize>,
}

impl Default for VersionPositions {
    fn default() -> Self {
        Self { shards: [0; VERSION_SHARDS], runs: HashMap::new() }
    }
}

/// Sharded in-memory MVCC version chain store with watermark-based garbage collection.
pub struct VersionStore {
    shards: Vec<RwLock<Shard>>,
    /// Next `seq` of each shard. Changed only while the shard is locked for writing.
    next_seqs: [AtomicU64; VERSION_SHARDS],
    /// Versions of large statements. A version is either here or in `shards`.
    runs: RwLock<Vec<Run>>,
    /// Length of `runs`, changed while it is locked.
    run_count: AtomicUsize,
    next_run_id: AtomicU64,
    total_versions: AtomicUsize,
    /// Number of versions ever added, incremented after each of them.
    additions: AtomicU64,
    last_gc_watermark: AtomicU64,
    /// Number of versions that the last garbage collection left.
    left_by_gc: AtomicUsize,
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
            runs: RwLock::new(Vec::new()),
            run_count: AtomicUsize::new(0),
            next_run_id: AtomicU64::new(0),
            total_versions: AtomicUsize::new(0),
            additions: AtomicU64::new(0),
            last_gc_watermark: AtomicU64::new(0),
            left_by_gc: AtomicUsize::new(0),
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
        for run in self.runs.read().unwrap().iter() {
            total += run.rows.capacity()
                + run.keys.capacity() * std::mem::size_of::<[u8; 8]>()
                + run.xmins.capacity() * std::mem::size_of::<TxnId>()
                + run.ends.capacity() * std::mem::size_of::<u32>();
        }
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

    /// `push_old_version` for a transaction that changes many rows in key order. Returns `false` without
    /// adding the version if there are too many runs to search. Undone by `remove_last_from_run`.
    pub fn push_to_run(
        &self,
        table_id: TableId,
        key: [u8; 8],
        xmin: TxnId,
        xmax: TxnId,
        row: &[u8],
    ) -> bool {
        const MAX_RUNS: usize = 256;
        let mut runs = self.runs.write().unwrap();
        let current = runs
            .iter()
            .rposition(|run| run.xmax == xmax && run.table_id == table_id)
            .filter(|&i| runs[i].takes(&key, row.len()));
        let i = match current {
            Some(i) => i,
            None => {
                if runs.len() >= MAX_RUNS || row.len() > Run::MAX_BYTES {
                    return false;
                }
                // If one is full, the next one will probably get as many versions.
                let full = runs.last().filter(|run| run.xmax == xmax && run.table_id == table_id);
                let (count, bytes) = full.map_or((0, 0), |run| (run.keys.len(), run.rows.len()));
                runs.push(Run {
                    id: self.next_run_id.fetch_add(1, Ordering::Relaxed),
                    table_id,
                    xmax,
                    keys: Vec::with_capacity(count),
                    xmins: Vec::with_capacity(count),
                    ends: Vec::with_capacity(count),
                    rows: Vec::with_capacity(bytes),
                    left: 0,
                    end: 0,
                });
                self.run_count.store(runs.len(), Ordering::Release);
                runs.len() - 1
            }
        };
        let run = &mut runs[i];
        run.keys.push(key);
        run.xmins.push(xmin);
        run.rows.extend_from_slice(row);
        run.ends.push(run.rows.len() as u32);
        run.left += 1;
        run.end = run.keys.len();
        self.total_versions.fetch_add(1, Ordering::Relaxed);
        self.additions.fetch_add(1, Ordering::Release);
        true
    }

    /// Key and row of the last version that `push_to_run` added for `xmax` and that is still there.
    pub fn last_in_run(&self, table_id: TableId, xmax: TxnId) -> Option<([u8; 8], Vec<u8>)> {
        let runs = self.runs.read().unwrap();
        let run = runs.iter().rfind(|run| run.xmax == xmax && run.table_id == table_id)?;
        let last = run.end.checked_sub(1)?;
        Some((run.keys[last], run.row(last).to_vec()))
    }

    /// Removes the version that `last_in_run` gives, for `ROLLBACK`.
    pub fn remove_last_from_run(&self, table_id: TableId, xmax: TxnId) {
        let mut runs = self.runs.write().unwrap();
        self.rollbacks.fetch_add(1, Ordering::Release);
        let Some(r) = runs.iter().rposition(|run| run.xmax == xmax && run.table_id == table_id) else { return };
        let run = &mut runs[r];
        // The entry stays, because readers remember how many they have seen.
        run.xmins[run.end - 1] = REMOVED;
        run.left -= 1;
        while run.end > 0 && run.xmins[run.end - 1] == REMOVED {
            run.end -= 1;
        }
        if run.left == 0 {
            runs.remove(r);
            self.run_count.store(runs.len(), Ordering::Release);
        }
        self.total_versions.fetch_sub(1, Ordering::Relaxed);
    }

    fn has_runs(&self) -> bool {
        self.run_count.load(Ordering::Acquire) != 0
    }

    /// Drops the version that `xmax` superseded, if no snapshot needs it. Not for `push_to_run`.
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
        let lk = VersionKey::from_slice(table_id, key);
        {
            let shard = self.shards[version_shard(table_id, key)].read().unwrap();
            let chain = shard.chains.get(&lk).map_or(&[][..], Chain::as_slice);
            for v in chain.iter().rev() {
                if vis.is_visible(v.xmin, v.xmax, snapshot) {
                    return Some(v.row_bytes.to_vec());
                }
            }
        }
        // A snapshot sees at most one version of a row, so it does not matter which are newer.
        if let (VersionKey::Key8(_, key), true) = (&lk, self.has_runs()) {
            for run in self.runs.read().unwrap().iter() {
                if let Some(i) = run.position(table_id, key) {
                    if vis.is_visible(run.xmins[i], run.xmax, snapshot) {
                        return Some(run.row(i).to_vec());
                    }
                }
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
        let mut converted_runs: HashMap<u64, (Vec<u8>, Vec<u32>)> = HashMap::new();
        for run in self.runs.read().unwrap().iter().filter(|run| run.table_id == table_id) {
            let (mut rows, mut ends) = (Vec::new(), Vec::new());
            for i in 0..run.keys.len() {
                if run.xmins[i] != REMOVED {
                    rows.extend_from_slice(&convert(run.row(i))?);
                }
                ends.push(rows.len() as u32);
            }
            converted_runs.insert(run.id, (rows, ends));
        }
        for run in self.runs.write().unwrap().iter_mut() {
            if let Some((rows, ends)) = converted_runs.remove(&run.id) {
                (run.rows, run.ends) = (rows, ends);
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
        for run in self.runs.read().unwrap().iter() {
            if run.table_id == table_id && matches!(vis.status_of(run.xmax), TxnStatus::Active) {
                found.extend(run.present().map(|i| (run.keys[i], run.xmax, run.row(i).to_vec())));
            }
        }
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
            self.shards.iter().zip(&self.next_seqs).zip(&mut positions.shards)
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
        if !self.has_runs() {
            positions.runs.clear();
            return Ok(());
        }
        let lens: HashMap<u64, usize> = {
            let runs = self.runs.read().unwrap();
            runs.iter().filter(|run| run.table_id == table_id).map(|run| (run.id, run.keys.len())).collect()
        };
        positions.runs.retain(|id, _| lens.contains_key(id));
        for (id, len) in lens {
            let seen = positions.runs.entry(id).or_default();
            if *seen == len {
                continue;
            }
            let mut added: Vec<([u8; 8], usize)> = Vec::new();
            let mut rows: Vec<u8> = Vec::new();
            if let Some(run) = self.runs.read().unwrap().iter().find(|run| run.id == id) {
                for i in (*seen..len).filter(|&i| run.xmins[i] != REMOVED) {
                    rows.extend_from_slice(run.row(i));
                    added.push((run.keys[i], rows.len()));
                }
            }
            let mut start = 0;
            for (key, end) in added {
                f(&key, &rows[start..end])?;
                start = end;
            }
            *seen = len;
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
                let in_chains = {
                    let shard = self.shards[version_shard(table_id, &key)].read().unwrap();
                    shard.chains.contains_key(&VersionKey::Key8(table_id, key))
                };
                let in_runs = || {
                    let runs = self.runs.read().unwrap();
                    runs.iter().any(|run| run.position(table_id, &key).is_some())
                };
                if in_chains || (self.has_runs() && in_runs()) {
                    f(key);
                }
            }
            return;
        }
        let mut changed: HashSet<[u8; 8]> = HashSet::new();
        for run in self.runs.read().unwrap().iter().filter(|run| run.table_id == table_id) {
            changed.extend(run.present().map(|i| run.keys[i]));
        }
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

    /// Drops the versions that no running or later snapshot sees, also those between two snapshots: next
    /// to a transaction that stays open, a row keeps one version for it and not one for each change.
    /// Does nothing if there is probably little to drop, which `oldest_needed_ts` helps to tell.
    /// Returns the number of reclaimed versions.
    pub fn gc(&self, oldest_needed_ts: Timestamp, txn_mgr: &TxnManager) -> usize {
        if self.total_versions.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        let prev_wm = self.last_gc_watermark.load(Ordering::Acquire);
        // While the oldest snapshot stays, only versions between snapshots can be dropped, and those added
        // since then by writes that had committed before. Look for them while that is cheap, and when
        // there are so many new versions that looking at all takes no longer than adding those did.
        const ALWAYS_COLLECT: usize = 64;
        const MIN_GROWTH: usize = 1024;
        let len = self.len();
        let grown = len >= MIN_GROWTH.max(2 * self.left_by_gc.load(Ordering::Relaxed));
        if oldest_needed_ts <= prev_wm && len > ALWAYS_COLLECT && !grown {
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

        let snapshots = txn_mgr.needed_snapshots();
        let vis = txn_mgr.visibility_guard();
        let needed = |xmin: TxnId, xmax: TxnId| match vis.commit_ts_of(xmax) {
            // If it is unknown when the version was created, any snapshot before `xmax` may see it.
            Some(superseded) => snapshots.see(vis.commit_ts_of(xmin).unwrap_or(0), superseded),
            None => true,
        };
        let mut reclaimed = 0usize;
        if self.has_runs() {
            let mut runs = self.runs.write().unwrap();
            runs.retain(|run| {
                // Neighbors usually have the same `xmin`.
                let mut last = REMOVED;
                let keep = run.xmins.iter().any(|&xmin| {
                    let new = xmin != last && xmin != REMOVED;
                    last = xmin;
                    new && needed(xmin, run.xmax)
                });
                if !keep {
                    reclaimed += run.left;
                }
                keep
            });
            self.run_count.store(runs.len(), Ordering::Release);
        }
        for shard in &self.shards {
            let mut shard = shard.write().unwrap();
            let Shard { chains, versions, added, .. } = &mut *shard;
            if chains.is_empty() {
                added.clear();
                shard.release_unused();
                continue;
            }
            chains.retain(|_, chain| {
                let dropped = chain.retain(|v| needed(v.xmin, v.xmax));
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
        self.left_by_gc.store(self.len(), Ordering::Relaxed);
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

    #[test]
    fn collecting_between_snapshots_changes_no_answer() {
        const ROWS: u64 = 40;
        let txns = TxnManager::new(1);
        let (collected, complete) = (VersionStore::new(), VersionStore::new());
        let key = |i: u64| i.to_be_bytes();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut random = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let mut current = [0u64; ROWS as usize];
        let mut open = Vec::new();
        let mut reads = Vec::new();
        let (mut most, mut dropped) = (0, 0);
        for step in 0..6000u64 {
            match random(8) {
                0 if open.len() < 5 => open.push(txns.begin()),
                1 if reads.len() < 5 => reads.push(txns.read_snapshot()),
                2 if !open.is_empty() => {
                    let snapshot = open.swap_remove(random(open.len() as u64) as usize);
                    txns.end_read_only(snapshot.txn_id);
                }
                3 if !reads.is_empty() => drop(reads.swap_remove(random(reads.len() as u64) as usize)),
                _ => {
                    let writer = txns.begin();
                    let in_run = random(2) == 0;
                    for i in (random(4)..ROWS).step_by(1 + random(9) as usize) {
                        let (xmin, row) = (current[i as usize], step.to_be_bytes());
                        if !in_run || !collected.push_to_run(1, key(i), xmin, writer.txn_id, &row) {
                            collected.push_old_version(1, &key(i), xmin, writer.txn_id, &row[..]);
                        }
                        complete.push_old_version(1, &key(i), xmin, writer.txn_id, &row[..]);
                        current[i as usize] = writer.txn_id;
                    }
                    txns.commit(writer.txn_id);
                }
            }
            if step % 3 == 0 {
                // As if there were many new versions.
                collected.left_by_gc.store(0, Ordering::Relaxed);
                dropped += collected.gc(txns.oldest_needed_ts(), &txns);
                most = most.max(collected.len());
            }
            if step % 20 == 0 {
                for snapshot in open.iter().copied().chain(reads.iter().map(|read| **read)) {
                    for i in 0..ROWS {
                        assert_eq!(
                            collected.find_visible(1, &key(i), &snapshot, &txns),
                            complete.find_visible(1, &key(i), &snapshot, &txns),
                            "step {step}, row {i}"
                        );
                    }
                }
            }
        }
        assert!(dropped > 10_000 && most < 2000, "{dropped} dropped, at most {most} kept");
    }

    #[test]
    fn a_long_transaction_keeps_one_version_of_each_row() {
        let txns = TxnManager::new(1);
        let store = VersionStore::new();
        let old = txns.begin();
        let mut previous = 0;
        let mut most = 0;
        for change in 0..50u8 {
            let writer = txns.begin();
            for i in 0..1000u64 {
                store.push_old_version(1, &i.to_be_bytes(), previous, writer.txn_id, vec![change]);
            }
            txns.commit(writer.txn_id);
            previous = writer.txn_id;
            store.gc(txns.oldest_needed_ts(), &txns);
            most = most.max(store.len());
        }
        assert!(most <= 2000, "{most} versions");
        for i in 0..1000u64 {
            assert_eq!(store.find_visible(1, &i.to_be_bytes(), &old, &txns), Some(vec![0]));
        }
        txns.end_read_only(old.txn_id);
        store.gc(txns.oldest_needed_ts(), &txns);
        assert!(store.is_empty());
    }

    #[test]
    fn runs_answer_like_single_versions() {
        let runs = VersionStore::new();
        let single = VersionStore::new();
        let txns = TxnManager::new(1);
        let key = |i: u64| (i * 3).to_be_bytes();
        let row = |i: u64, version: u64| vec![(i + version) as u8; (i % 50) as usize];
        const ROWS: u64 = 40_000;
        let (mut from_runs, mut from_single) = (VersionPositions::default(), VersionPositions::default());
        let added = |store: &VersionStore, positions: &mut VersionPositions| {
            let mut rows = Vec::new();
            store
                .for_each_added(1, positions, |key, row| {
                    rows.push((*key, row.to_vec()));
                    Ok::<_, ()>(())
                })
                .unwrap();
            rows.sort();
            rows
        };
        let mut readers = vec![txns.begin()];
        let mut previous = 0;
        // Two statements of each transaction overlap. The last transaction stays open.
        let mut last = readers[0].txn_id;
        for version in 0..3 {
            let writer = txns.begin();
            last = writer.txn_id;
            for i in (version * 100..ROWS / 2).chain(ROWS / 2..ROWS) {
                assert!(runs.push_to_run(1, key(i), previous, last, &row(i, version)));
                single.push_old_version(1, &key(i), previous, last, row(i, version));
                if i == 1000 || i == ROWS - 1 {
                    assert_eq!(added(&runs, &mut from_runs), added(&single, &mut from_single));
                }
            }
            if version < 2 {
                txns.commit(last);
                readers.push(txns.begin());
                previous = last;
            }
        }
        // Another table and another transaction in between.
        let other = txns.begin();
        assert!(runs.push_to_run(2, key(7), 0, other.txn_id, b"other"));
        single.push_old_version(2, &key(7), 0, other.txn_id, b"other".to_vec());

        let same = |what: &str, readers: &[Snapshot]| {
            assert_eq!(runs.len(), single.len(), "{what}");
            for reader in readers {
                for i in (0..ROWS + 5).step_by(37) {
                    for table in [1, 2] {
                        assert_eq!(
                            runs.find_visible(table, &key(i), reader, &txns),
                            single.find_visible(table, &key(i), reader, &txns),
                            "{what}: row {i}"
                        );
                    }
                }
            }
            let uncommitted = |store: &VersionStore| {
                let mut rows = store.uncommitted_changes(1, &txns);
                rows.sort();
                rows
            };
            assert_eq!(uncommitted(&runs), uncommitted(&single), "{what}");
            for count in [50, 3 * ROWS] {
                let found = |store: &VersionStore| {
                    let mut found = Vec::new();
                    let keys: Vec<_> = (0..count).map(|i| (i * 2).to_be_bytes()).collect();
                    store.for_each_with_versions(1, keys.into_iter(), |key| found.push(key));
                    found
                };
                assert_eq!(found(&runs), found(&single), "{what}");
            }
        };
        same("all versions", &readers);
        let undo = |i: u64| {
            let popped = single.pop_version_by_xmax(1, &key(i), last).unwrap();
            assert_eq!(runs.last_in_run(1, last), Some((key(i), popped.row_bytes.to_vec())));
            runs.remove_last_from_run(1, last);
        };
        (ROWS - 1000..ROWS).rev().for_each(undo);
        same("a part of a transaction undone", &readers);
        for i in ROWS - 700..ROWS {
            assert!(runs.push_to_run(1, key(i), previous, last, &row(i, 7)));
            single.push_old_version(1, &key(i), previous, last, row(i, 7));
        }
        assert_eq!(added(&runs, &mut from_runs), added(&single, &mut from_single));
        // Those before the first part, which are behind removed ones, follow.
        (ROWS - 700..ROWS).rev().for_each(undo);
        (ROWS - 1300..ROWS - 1000).rev().for_each(undo);
        same("and a part of the rest", &readers);
        for store in [&runs, &single] {
            store.convert_rows(1, |row| Ok::<_, ()>([row, b"new"].concat())).unwrap();
            assert!(store.convert_rows(1, |_| Err::<Vec<u8>, _>(())).is_err());
        }
        same("converted", &readers);
        txns.end_read_only(readers.remove(0).txn_id);
        for store in [&runs, &single] {
            store.gc(txns.oldest_needed_ts(), &txns);
        }
        same("after collecting some", &readers);
        assert_eq!(runs.runs.read().unwrap().iter().filter(|run| run.table_id == 1).count(), 6);
        for id in readers.drain(..).map(|reader| reader.txn_id) {
            txns.end_read_only(id);
        }
        txns.commit(last);
        txns.commit(other.txn_id);
        runs.gc(txns.oldest_needed_ts(), &txns);
        assert!(runs.is_empty() && !runs.has_runs() && runs.approx_bytes() == 0);
        assert!(added(&runs, &mut from_runs).is_empty() && from_runs.runs.is_empty());

        // Too many runs to search: the caller keeps the version the other way.
        let writer = txns.begin();
        let placed = (0..1000u64).rev().filter(|&i| runs.push_to_run(1, key(i), 0, writer.txn_id, b"x")).count();
        assert_eq!((placed, runs.len()), (256, 256));
    }
}
