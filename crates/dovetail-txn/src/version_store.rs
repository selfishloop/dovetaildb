use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

use dovetail_common::{TableId, TxnId};

use crate::snapshot::{Snapshot, Timestamp, TxnManager};

const VERSION_SHARDS: usize = 64;

#[inline]
fn version_shard(table_id: TableId, key: &[u8]) -> usize {
    let mut h = (table_id as u64).wrapping_mul(0x517C_C1B7_2722_0A95);
    for &b in key.iter().take(8) {
        h = h.wrapping_mul(0x100000001b3) ^ (b as u64);
    }
    (h as usize) & (VERSION_SHARDS - 1)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum VersionKey {
    Key8(TableId, [u8; 8]),
    Var(TableId, Vec<u8>),
}

impl VersionKey {
    #[inline]
    fn from_slice(table_id: TableId, key: &[u8]) -> Self {
        if key.len() == 8 {
            let mut arr = [0u8; 8];
            arr.copy_from_slice(key);
            VersionKey::Key8(table_id, arr)
        } else {
            VersionKey::Var(table_id, key.to_vec())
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
    pub row_bytes: Vec<u8>,
}

/// Sharded in-memory MVCC version chain store with watermark-based garbage collection.
pub struct VersionStore {
    shards: Vec<RwLock<HashMap<VersionKey, VecDeque<OldVersion>>>>,
    total_versions: AtomicUsize,
    last_gc_watermark: AtomicU64,
    gc_in_progress: AtomicBool,
    /// Incremented before a rollback removes a version.
    rollbacks: AtomicU64,
    /// Rows of autocommit writes that may be committed already but are not fully indexed yet.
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
            shards.push(RwLock::new(HashMap::new()));
        }
        Self {
            shards,
            total_versions: AtomicUsize::new(0),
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
            let map = shard.read().unwrap();
            for (k, chain) in map.iter() {
                let key_extra = match k {
                    VersionKey::Key8(_, _) => 0,
                    VersionKey::Var(_, v) => v.capacity(),
                };
                total += std::mem::size_of::<VersionKey>() + key_extra;
                for v in chain {
                    total += std::mem::size_of::<OldVersion>() + v.row_bytes.capacity();
                }
            }
        }
        total
    }

    /// Prepends a superseded row version onto the head (newest-first) of the key's version chain.
    pub fn push_old_version(
        &self,
        table_id: TableId,
        key: &[u8],
        xmin: TxnId,
        xmax: TxnId,
        row_bytes: Vec<u8>,
    ) {
        let shard = version_shard(table_id, key);
        let lk = VersionKey::from_slice(table_id, key);
        let mut map = self.shards[shard].write().unwrap();
        let chain = map.entry(lk).or_default();
        chain.push_front(OldVersion {
            xmin,
            xmax,
            row_bytes,
        });
        self.total_versions.fetch_add(1, Ordering::Relaxed);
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
        let mut map = self.shards[shard].write().unwrap();
        self.rollbacks.fetch_add(1, Ordering::Release);
        let popped = if let Some(chain) = map.get_mut(&lk) {
            if let Some(pos) = chain.iter().position(|v| v.xmax == aborted_txn_id) {
                chain.remove(pos)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(chain) = map.get(&lk) {
            if chain.is_empty() {
                map.remove(&lk);
            }
        }
        if popped.is_some() {
            self.total_versions.fetch_sub(1, Ordering::Relaxed);
        }
        popped
    }

    /// Walks the version chain for `(table_id, key)` to find the exact historical version visible to `snapshot`.
    /// Enforces global lock order `txn_mgr.statuses` -> `version_store.shard` (prevents 3-thread RwLock deadlock).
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
        let map = self.shards[shard].read().unwrap();
        let chain = map.get(&lk)?;
        for v in chain {
            if vis.is_visible(v.xmin, v.xmax, snapshot) {
                return Some(v.row_bytes.clone());
            }
        }
        None
    }

    /// Number of versions removed by rollbacks so far. If it is the same before and after a reader has
    /// looked at an index and at this store, no version moved back into the index unnoticed.
    pub fn rollbacks(&self) -> u64 {
        self.rollbacks.load(Ordering::Acquire)
    }

    /// Calls `f` with every row of `table_id` (8-byte keys) whose version visible to `snapshot` has been
    /// superseded and is kept here. No locks are held during the calls.
    pub fn for_each_visible<E>(
        &self,
        table_id: TableId,
        snapshot: &Snapshot,
        txn_mgr: &TxnManager,
        mut f: impl FnMut([u8; 8], &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.is_empty() {
            return Ok(());
        }
        let mut found: Vec<([u8; 8], Vec<u8>)> = Vec::new();
        for shard in &self.shards {
            {
                let vis = txn_mgr.visibility_guard();
                let map = shard.read().unwrap();
                for (key, chain) in map.iter() {
                    let VersionKey::Key8(tid, key) = key else {
                        continue;
                    };
                    if *tid != table_id {
                        continue;
                    }
                    if let Some(v) = chain.iter().find(|v| vis.is_visible(v.xmin, v.xmax, snapshot)) {
                        found.push((*key, v.row_bytes.clone()));
                    }
                }
            }
            for (key, row) in found.drain(..) {
                f(key, &row)?;
            }
        }
        Ok(())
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
    /// Enforces global lock order `txn_mgr.statuses` -> `version_store.shard` (prevents 3-thread RwLock deadlock).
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
            let mut map = shard.write().unwrap();
            if map.is_empty() {
                continue;
            }
            map.retain(|_, chain| {
                let before = chain.len();
                chain.retain(|v| match vis.commit_ts_of(v.xmax) {
                    // Version was superseded before every active snapshot -> safe to drop!
                    Some(cts) if cts < oldest_needed_ts => false,
                    _ => true,
                });
                reclaimed += before - chain.len();
                !chain.is_empty()
            });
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
