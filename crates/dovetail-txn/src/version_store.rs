use std::collections::{HashMap, VecDeque};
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
    shards: Vec<RwLock<HashMap<(TableId, Vec<u8>), VecDeque<OldVersion>>>>,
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
        Self { shards }
    }

    /// Prepends a superseded row version onto the head (newest-first) of the key's version chain.
    pub fn push_old_version(
        &self,
        table_id: TableId,
        key: &[u8],
        xmin: TxnId,
        xmax: TxnId,
        mut row_bytes: Vec<u8>,
    ) {
        if row_bytes.len() >= 16 {
            row_bytes[8..16].copy_from_slice(&xmax.to_le_bytes());
        }
        let shard = version_shard(table_id, key);
        let mut map = self.shards[shard].write().unwrap();
        let chain = map.entry((table_id, key.to_vec())).or_default();
        chain.push_front(OldVersion {
            xmin,
            xmax,
            row_bytes,
        });
    }

    /// Removes the most recent version pushed by `aborted_txn_id` (used during `ROLLBACK`).
    pub fn pop_version_by_xmax(
        &self,
        table_id: TableId,
        key: &[u8],
        aborted_txn_id: TxnId,
    ) -> Option<OldVersion> {
        let shard = version_shard(table_id, key);
        let mut map = self.shards[shard].write().unwrap();
        let lk = (table_id, key.to_vec());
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
        let shard = version_shard(table_id, key);
        let map = self.shards[shard].read().unwrap();
        let chain = map.get(&(table_id, key.to_vec()))?;
        for v in chain {
            if txn_mgr.is_visible(v.xmin, v.xmax, snapshot) {
                return Some(v.row_bytes.clone());
            }
        }
        None
    }

    /// Garbage-collects all historical versions whose `xmax` committed strictly before `oldest_active_read_ts`.
    /// Returns the number of reclaimed versions.
    pub fn gc(&self, oldest_active_read_ts: Timestamp, txn_mgr: &TxnManager) -> usize {
        let mut reclaimed = 0usize;
        for shard in &self.shards {
            let mut map = shard.write().unwrap();
            map.retain(|_, chain| {
                let before = chain.len();
                chain.retain(|v| {
                    match txn_mgr.commit_ts_of(v.xmax) {
                        // Version was superseded before every active snapshot -> safe to drop!
                        Some(cts) if cts < oldest_active_read_ts => false,
                        _ => true,
                    }
                });
                reclaimed += before - chain.len();
                !chain.is_empty()
            });
        }
        reclaimed
    }
}
