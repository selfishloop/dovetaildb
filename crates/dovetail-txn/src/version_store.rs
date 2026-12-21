use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::RwLock;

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

    /// Garbage-collects all historical versions whose `xmax` committed strictly before `oldest_active_read_ts`.
    /// Returns the number of reclaimed versions.
    /// Enforces global lock order `txn_mgr.statuses` -> `version_store.shard` (prevents 3-thread RwLock deadlock).
    pub fn gc(&self, oldest_active_read_ts: Timestamp, txn_mgr: &TxnManager) -> usize {
        if self.total_versions.load(Ordering::Relaxed) == 0 {
            return 0;
        }
        let prev_wm = self.last_gc_watermark.load(Ordering::Acquire);
        if oldest_active_read_ts <= prev_wm {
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
                    Some(cts) if cts < oldest_active_read_ts => false,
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
            .fetch_max(oldest_active_read_ts, Ordering::Release);
        reclaimed
    }
}
